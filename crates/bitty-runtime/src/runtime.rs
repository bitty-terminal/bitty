//! Owned runtime orchestration: PTY, parser, terminal state, renderer, and surface.
//!
//! This module owns the Correct Terminal data flow described in the
//! terminal-state-rfc pipeline overview:
//!
//! ```text
//! PTY bytes -> VT Parser -> TerminalAction -> Terminal State -> Snapshot + Damage
//!                                  |                |
//!                                  v                v
//!                         cold-path queue      GridRenderer -> DrawList -> Surface::present
//!                                  |                ^
//!                                  +--> bounded side queue --> PluginHost (accepted contracts)
//!                                         |   owned EventPipeline + SideQueue<HostObservation>
//!                                  v
//!                                   grant checks / DropPolicy DropOldest (accepted v1 default, OQ-013 closed) / interception stubs
//! ```
//!
//! The hot path never touches Lua, plugins, or the cold queue beyond pushing
//! bounded events. The cold-path queue is strictly bounded so untrusted PTY
//! bytes cannot grow the heap without limit (T-01). When full, the oldest
//! event is dropped and a counter increments, mirroring terminal-state's
//! reply-cap policy.
//!
//! Multi-pane extension (CTX-0023): `Runtime` owns a `LayoutNode` tree and a
//! `Focus` state. `set_layout` replaces the tree; `tick` reflows the tree
//! into the current container `Rect` (cell coordinates) via `LayoutNode::reflow`,
//! then renders per leaf: each leaf `View`'s `cols`/`rows` and `origin` are
//! updated to its allocation, a viewport snapshot slice is rendered through the
//! shared `GridRenderer` (translated to the leaf's pixel origin), and the
//! combined `DrawList` is presented once via the headless software seam.
//! Layout math remains headless-testable without GPU/window; the software
//! present proves split/stack/overlay composition.
//!
//! Per-pane shells (CTX-0176): every split leaf may own a private
//! [`PaneSession`](Runtime::spawn_shell_for_view) — its own parser, grid
//! state, and PTY triple — so panes stop mirroring the single primary
//! session. The runtime-global primary grid belongs to exactly one leaf, the
//! `primary_view` (CTX-0359: the leaf focused when the primary shell
//! attached); every other session-less leaf renders erased. Input routes to
//! the focused leaf's own writer only, falling back to the primary writer
//! exclusively on the primary owner (see [`Runtime::push_input_bytes`]);
//! [`Runtime::tick`] renders each leaf from its own grid; [`Runtime::poll_pty`]
//! drains every session. [`Runtime::close_pane_session`] tears a leaf's child
//! down.
//!
//! # Plugin-host wiring (CTX-0027) — accepted contracts, implementation not yet verified
//!
//! This module owns a [`bitty_plugin_host::PluginHost`] behind the cold path.
//! The host tracks two accepted contracts: `plugin-platform-rfc.md`
//! (`accepted` 2026-08-27, closed `OQ-011`/`OQ-012`/`OQ-013`) and
//! `isolation-resource-rfc.md` (`accepted` 2026-08-28, closed `OQ-014`)
//! (bitty-docs open-questions register). The wiring is headless-testable
//! and introduces no window, GPU, or Lua VM coupling:
//!
//! - **Owned host:** `Runtime` owns one `PluginHost` (always present, not feature-gated
//!   for this slice). Construction uses the **accepted v1 default**
//!   [`bitty_plugin_host::DropPolicy::DropOldest`] with per-queue `64` and side queue `128`
//!   per the accepted Plugin Platform RFC (2026-08-27, frontmatter `status: accepted`;
//!   bitty-docs open-questions register).
//!   This choice **closes `OQ-013` § “Delivery, ordering, batching, and coalescing”**
//!   (point 3) as the accepted v1 default. Callers that
//!   need `DropNewest` must construct via [`Runtime::with_plugin_host`] / [`Runtime::with_plugin_drop_policy`]
//!   or replace the host via [`Runtime::plugin_host_mut`]; `DropNewest` remains
//!   available via explicit opt-in but is not the v1 default.
//! - **Cold → side bridging (ADR-0003 rule 4):** `handle_pty_bytes` pushes bounded
//!   [`crate::queue::ColdEvent`]s to the `ColdQueue` *and* non-blocking bounded
//!   [`bitty_plugin_host::HostObservation`]s to the host's [`bitty_plugin_host::SideQueue`].
//!   The side queue is strictly bounded and never blocks the producer; when full the
//!   oldest observation is dropped and the count is exposed for `bitty plugin doctor` via
//!   [`Runtime::plugin_side_dropped`]/[`Runtime::plugin_total_dropped`].
//! - **Event routing:** `register_plugin` validates and registers a manifest via
//!   `declare → resolve → register`; subscriptions and publishing go through the
//!   host's [`bitty_plugin_host::EventPipeline`]. Interception handlers are synchronous,
//!   veto-wins, fail-closed on timeout (CTX-0465), and remain cold-path only (the four v1 points
//!   `intercept.command-dispatch/terminal-spawn/paste/open-url`).
//! - **Grant stubs:** `is_capability_granted`, `insert_grant`, `revoke_grant`, and
//!   `dispatch_command` (grant-checked) are headless stubs with no file I/O; they
//!   intersect the manifest's declared capabilities with the grant store.
//! - **No hot-path coupling:** plugins never observe `byte-received` / `cell-changed` /
//!   per-byte signals; only bounded post-state observations cross the queue.
//! - **Honest gaps:** Lua VM creation/execution, real capability consent UX, handler
//!   execution with budgets/timeouts (OQ-014), and actual command invocation via the
//!   plugin VM remain deferred. This slice only wires the host-owned data structures
//!   and the bounded crossing.

use crate::PanelLayoutMode;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use bitty_platform::{
    Clipboard, CursorPosition, KeyEvent, MouseButton, PhysicalSize, PlatformEvent, PressState,
    ScaleFactor, ScrollDelta, WindowEventKind,
};
use bitty_pty::{Pty, PtyBuilder, PtyReader, PtyWriter};
use bitty_render::{
    CrossFontRasterizer, FallbackRasterizer, RenderError,
    frame::{FrameMode, FramePlan},
    glyph::{
        BitmapFormat, FontId, FontQuery, FontStyle, GlyphBitmap, GlyphMetrics, GlyphRasterizer,
        RasterKey,
    },
    gpu::{GpuContext, PresentMode, Surface, SurfaceConfig, SurfaceFormat},
    grid::{CellMetrics, DrawList, GridRenderer, ScrollCopy, ThemePalette},
    grid_from_surface_extent, sanitize_dpi_scale,
    windows::{WindowPresentReport, WindowSurfaceError, WindowSurfaces},
};
use bitty_term_state::search::{SearchMatch, SearchOptions};
use bitty_term_state::{
    Cell, Damage, DamageRect, DamagedRegion, ResizeReport, Snapshot, State, TerminalAction,
};
use bitty_ui::{
    CellPos, FloatStore, Focus, FocusDirection, Gaps, LayoutNode, OverlayTier, PersistentSelection,
    PinnedStore, Rect as UiRect, ScratchpadGeometry, Scratchpads, SearchHighlight, Selection,
    SelectionKind, View, ViewId, search::SearchState,
};
use bitty_vt::{
    BoundedString, ClipboardOp, DynamicColorOp, DynamicColorTarget, Notification,
    NotificationSource, PaletteColorOp, Parser, SequenceKind,
};

use bitty_plugin_host::{
    CapabilityId, DropPolicy, Event, EventKind, GrantRecord, HostObservation, InterceptionDecision,
    PluginHost, PluginId, PluginManifest, QualifiedName,
};

use crate::config::{RuntimeConfig, TextStack};
use crate::error::RuntimeError;
use crate::hang_watchdog::HangGauges;
use crate::queue::{ColdEvent, ColdQueue};

pub mod animations;
pub mod background_images;
mod band_geometry;
pub mod band_host;
pub mod band_slots;
pub mod bell;
pub mod chrome_band;
pub mod click;
pub mod close_confirm;
pub mod component_host;
pub mod copy_mode;
pub mod cw_live;
pub mod fx;
pub mod input;
pub mod kitty_file;
pub mod kitty_images;
pub mod layout_focus;
pub mod live_config;
pub mod log_throttle;
pub mod memory;
pub mod mouse_chrome;
pub mod mouse_encode;
pub mod pane_cwd;
pub mod panel_content;
pub mod panel_declaration;
pub mod panel_persist;
pub mod panel_restore;
pub mod panel_rules;
pub mod panes;
pub mod plaintext_url;
pub mod plugin;
pub mod pointer;
pub mod present;
pub mod pty;
pub mod resize;
pub mod scene_present;
pub mod scrollbar;
pub mod search;
pub mod search_host;
pub mod search_mode;
pub mod selection;
pub mod session;
pub mod shell_jump;
pub mod submit_host;
pub mod tabs;
pub mod ui_panel;
pub mod workspace_memory;
pub mod workspaces;

pub use self::animations::{
    AnimationCurve, AnimationKind, AnimationPolicy, ClosingFrame, MAX_CONCURRENT_ANIMATIONS,
    PanelAnimator, PanelBounds, ReducedMotionMode,
};
pub use self::fx::{
    FX_PULSE_DURATION_MS, FX_PULSE_QUEUE_CAPACITY, FxPulseQueue, FxPulseTracker, QueuedFxPulse,
};
pub use self::kitty_file::KittyLocalReadError;
pub use self::kitty_images::{KittyDisplayOutcome, KittyImageError};
pub use self::present::{ImeCursorArea, PresentStats};
pub use self::scene_present::{SCENE_A11Y_KIND, SceneA11yRun, SceneFrameReport};
pub use self::search_host::{
    ClipboardCaller, HostOpError, SearchHostQuery, SearchResultHandle, SelectionDriveOutcome,
    SelectionHandle, YankOutcome,
};

// Re-exported so the IME contract tests share the one definition of the
// post-commit echo bound rather than restating its value (CTX-0783).
pub use self::input::IME_COMMIT_ECHO_WINDOW;

use self::click::ClickTracker;
use self::close_confirm::PendingCloseConfirm;
use self::input::ImeKeyClaim;
use self::layout_focus::{default_container, default_layout};
use self::mouse_chrome::{
    AltDragState, BorderDragState, FloatResizeState, HoverPending, TiledDragState,
};
use self::panes::PaneSession;
use self::present::{AnyRasterizer, ImeCaret, select_renderer};
use self::scrollbar::ScrollbarDrag;
use self::ui_panel::{
    PanelContentEvent, PanelContentInputQueue, UiPanelLayerRecord, UiPanelReleaseRecord,
};
use self::workspaces::{PendingWsClose, WorkspaceSlot};

/// The Correct Terminal orchestration: owns PTY, parser, terminal state,
/// renderer, surface, and the bounded cold-path queue.
///
/// # Ownership
///
/// - **PTY**: optional until [`Runtime::spawn_shell`] succeeds; process
///   lifecycle, resize, and backpressure are encapsulated in `bitty-pty`.
/// - **Parser + State**: the only write path into terminal truth; `State`
///   is mutated exclusively through `Parser`-produced `TerminalAction`s.
/// - **Renderer + Surface**: the renderer consumes `Snapshot + Damage`
///   only; the surface is always the headless software fake in this slice.
///   A real GPU surface requires an async `GpuContext::initialize` and a
///   live `SurfaceTarget` — both are honest env-gated gaps documented
///   below and remain unavailable on headless CI.
/// - **Cold queue**: bounded, drop-oldest when full, observed by the future
///   plugin host without ever borrowing hot-path state mutably.
/// - **Layout + Focus**: owned `LayoutNode` tree and `Focus` state. The tree
///   is deterministically laid out into the current container `Rect` via
///   `LayoutNode::reflow`; per-leaf tick renders each `View` allocation.
///
/// # Threading
///
/// This type is `!Send` only because `bitty_render::grid::GridRenderer`
/// contains a cache whose rasterizer is not `Send` today. Headless tests
/// drive the runtime on one thread. Future slices that need cross-thread
/// ownership will parameterise the rasterizer or wrap access.
///
/// # Headless vs real split (honest)
///
/// - **Headless (CI, default):** `Runtime::new` builds a `Surface::headless`
///   with the config-derived pixel extent and a deterministic rasterizer.
///   `tick` composites `DrawList + Atlas` onto an in-memory RGBA buffer via
///   `Surface::headless_present`. No display server, window, adapter, or
///   font file is contacted. This proves the full byte-to-photon path
///   without GPU. It is the only path CI verifies.
/// - **Real (env-gated):** attaching a real window surface requires
///   `GpuContext::initialize().await` on a machine with a working driver and
///   a live `SurfaceTarget` from `bitty_platform::WindowHandle`. Those APIs
///   return `RenderError::NoCompatibleAdapter` on headless runners and are
///   covered only by manual or env-gated tests (`BITTY_RENDER_GPU_TESTS=1`
///   in `bitty-render`). This crate does not yet expose an `attach_gpu`
///   API; callers must not describe it as implemented.
///
/// Accepted v1 defaults for the plugin-host wiring per the accepted contracts.
/// These satisfy bounded-queue invariants and are headless-testable; pipeline
/// `64` / side `128` and batch `32`/`8 KiB` are the accepted OQ-014 baseline
/// per the accepted Isolation Resource RFC (closed OQ-014 on 2026-08-28;
/// bitty-docs open-questions register), while the drop policy is OQ-013 closed
/// per the accepted Plugin Platform RFC.
pub const DEFAULT_PLUGIN_PIPELINE_CAPACITY: usize = bitty_plugin_host::DEFAULT_QUEUE_CAPACITY;
/// Side queue capacity for [`HostObservation`] (ADR-0003 rule 4).
pub const DEFAULT_PLUGIN_SIDE_CAPACITY: usize = 128;
/// Accepted v1 default drop policy — `DropOldest` (OQ-013 closed decision point).
///
/// Per the accepted Plugin Platform RFC (2026-08-27, frontmatter `status: accepted`;
/// bitty-docs open-questions register).
pub const DEFAULT_PLUGIN_DROP_POLICY: DropPolicy = DropPolicy::DropOldest;

/// Bounded pending input buffer (keyboard bytes awaiting PTY write or
/// headless observation). Mirrors the cold-queue bound philosophy (T-01) but
/// for the input path; 8 KiB is enough for burst typing without unbounded
/// growth. When full, oldest bytes are dropped and counted via
/// `pending_input_dropped`.
const MAX_PENDING_INPUT: usize = 8192;

/// Cross-thread PTY readability callback.
///
/// Invoked exactly once per forwarded batch plus once on EOF (CTX-0476 waker
/// merge) from the forwarder thread — never on a timer, never when quiet.
/// Production wires this to [`bitty_platform::EventWaker::wake_pty`];
/// headless tests wire it to a counter/channel. Only `Send` is required:
/// the forwarder thread owns its clone and is the sole caller.
pub type PtyWaker = std::sync::Arc<dyn Fn() + Send + Sync + 'static>;

/// Forwarding channel capacity for the wakeup pump (chunks).
///
/// Matches [`bitty_pty::CHANNEL_CAPACITY_CHUNKS`] so each stage stays within
/// the documented bound. Worst-case total buffered when the wakeup pump is
/// active is 2 x 256 KiB (original pump channel plus forwarding channel),
/// still bounded, fail-closed, and backpressured end to end.
pub const PTY_FORWARD_CAPACITY_CHUNKS: usize = bitty_pty::CHANNEL_CAPACITY_CHUNKS;

/// Bounded join wait for PTY forwarder threads on teardown paths (CTX-0472).
///
/// Forwarder threads block in `PtyReader::recv` until the pump reaches EOF
/// (child exit / `Pty` drop) or the forwarding consumer is dropped. Teardown
/// must never hang the owner on a wedged child: joins wait at most this
/// long, then detach and report the leak via the `bool` return. generous
/// for prompt EOF (local PTY teardown is sub-millisecond) while bounding
/// worst-case `Drop` latency.
pub const FORWARDER_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// Poll interval while waiting for a forwarder thread to finish (CTX-0472).
///
/// Keeps timeout joins responsive without spinning: the join loop parks
/// briefly between `is_finished` polls.
const FORWARDER_JOIN_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// Joins a PTY forwarder thread with a bounded wait (CTX-0472).
///
/// Polls `is_finished` until `timeout` elapses, then joins when finished.
/// Returns `true` when the thread was joined, `false` on timeout (the
/// handle is dropped detached; the thread still owns its `PtyReader` and
/// exits on EOF/disconnect without touching `Runtime` state). Never blocks
/// on the forwarder beyond `timeout` plus one poll slice. The timeout
/// diagnostic is a best-effort stderr write and can itself wait on a blocked
/// stderr pipe, so a caller must not treat this helper as signal-safe or as a
/// hard wall-clock bound when stderr is wedged. Pure move helper shared by the
/// primary and per-pane teardown paths.
pub(super) fn join_forwarder_with_timeout(
    handle: std::thread::JoinHandle<()>,
    timeout: std::time::Duration,
) -> bool {
    let start = std::time::Instant::now();
    // Fast path: already finished (common on EOF-driven teardown).
    if handle.is_finished() {
        let _ = handle.join();
        return true;
    }
    while start.elapsed() < timeout {
        std::thread::sleep(FORWARDER_JOIN_POLL);
        if handle.is_finished() {
            let _ = handle.join();
            return true;
        }
    }
    // Timeout: detach rather than hang teardown. The thread exits on
    // EOF/disconnect; its waker clone may fire once post-detach, so wakers
    // must stay idempotent and Runtime-independent (see `PtyWaker` docs).
    // Issue #2570 telemetry: callers discard the boolean, so a detached
    // forwarder used to be silent. One line per timed-out forwarder names the
    // likely cause (the forwarder exits on EOF/disconnect) and the bound, so
    // a lingering process's thread table has a matching log line. The write is
    // best-effort: this runs on the `Drop for Runtime` path, where `eprintln!`
    // would panic on a failed stderr write.
    {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "bitty: PTY forwarder join timed out after {} ms; detached (the forwarder exits on EOF/disconnect)",
            timeout.as_millis()
        );
    }
    false
}

/// Builds the headless mirror a runtime keeps while the real surface is
/// owned by the off-thread presenter (bitty#2830).
///
/// The mirror carries the same extent, opacity, and theme so `surface_extent`,
/// `present_plan_extent`, opacity queries, and memory accounting keep their
/// existing semantics. It holds no pixel buffer (configuration only), so it
/// never allocates a window-sized RGBA surface.
fn headless_mirror(
    extent: PhysicalSize,
    opacity: f32,
    theme: ThemePalette,
) -> Result<Surface, RuntimeError> {
    let config = SurfaceConfig::new(extent, SurfaceFormat::Bgra8UnormSrgb, PresentMode::Fifo)?
        .with_opacity(opacity);
    let surface = Surface::headless_with_config(config)?;
    surface.set_theme_palette(theme);
    Ok(surface)
}

/// Maximum chunks drained per [`Runtime::poll_pty`] call (CTX-0476).
///
/// Replaces the prior 1024-chunk collect (8 MiB worst-case stall on the
/// render thread). Issue #3122 raises it from 32 to 64 chunks: each stage
/// buffers `CHANNEL_CAPACITY_CHUNKS` = 32 chunks, so 64 x 8 KiB = 512 KiB
/// lets one poll catch up both pump stages without stalling a frame, and a
/// large synchronized frame (`DECSET 2026`) drains in fewer event-loop
/// turns (see `POLL_PTY_SYNC_MAX_CHUNKS` for the burst budget).
pub const POLL_PTY_MAX_CHUNKS: usize = 64;

/// Maximum bytes drained per [`Runtime::poll_pty`] call (CTX-0476).
///
/// Byte budget mirrors the chunk budget at the maximum chunk size
/// (`POLL_PTY_MAX_CHUNKS` × `READ_CHUNK_SIZE`); a flood of max-size chunks
/// stops at the same bound as a flood of small ones. The remainder stays
/// queued under backpressure for the next frame.
pub const POLL_PTY_MAX_BYTES: usize = POLL_PTY_MAX_CHUNKS * bitty_pty::READ_CHUNK_SIZE;

/// Time budget per [`Runtime::poll_pty`] call (CTX-0476).
///
/// Parsing is CPU-bound; without a time bound a hostile child emitting
/// pathological escape sequences could stall the render thread even within
/// the byte budget. 10 ms keeps the poll inside a frame budget (mirrors
/// `SYNC_UPDATE_DEFER_TIMEOUT` order and the 10 ms spawn-poll cadence);
/// the remainder is picked up on the next poll.
pub const POLL_PTY_TIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(10);

/// Maximum chunks drained per [`Runtime::poll_pty`] call while a visible
/// session holds `DECSET 2026` (issue #3122).
///
/// A synchronized-output batch is atomic: every intermediate state inside
/// `\x1b[?2026h ... \x1b[?2026l` is invisible to the user, and a TUI
/// `writePrepend` (expand/collapse, panel or workspace switch) is hundreds
/// of KiB to several MiB. Draining it under the ordinary 64-chunk budget
/// takes dozens of event-loop turns; if any of them is missed the deferral
/// expires and the scrollback repaints top-to-bottom in pieces. 256 chunks
/// (2 MiB) covers the observed burst in one pump turn while staying a hard
/// bound: the remainder still waits in the bounded channels under
/// backpressure.
pub const POLL_PTY_SYNC_MAX_CHUNKS: usize = 256;

/// Wall-clock budget per [`Runtime::poll_pty`] call while a visible session
/// holds `DECSET 2026` (issue #3122).
///
/// The chunk burst budget above still has to be bounded in time, because
/// parsing is CPU-bound and the bytes are untrusted. 20 ms is the largest
/// cost worth paying to finish an atomic frame in one turn (one skipped
/// frame of latency) and still short enough that a hostile flood cannot
/// stall the render thread; the remainder drains on the follow-up wake the
/// budget cut arms.
pub const POLL_PTY_SYNC_TIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(20);

/// Full compact banner visible duration (CTX-0192).
///
/// A gated paste shows the compact one-line summary for this long, then
/// collapses to [`PASTE_BANNER_FLASH_TEXT`] while the paste still pends.
/// The flash keeps the never-silent signal without occluding the grid.
pub const PASTE_BANNER_FULL_DURATION: std::time::Duration = std::time::Duration::from_secs(4);

/// Auto-cancel timeout for pending paste confirmation (issue #1438).
///
/// A gated paste that has not been confirmed (`Enter` while the banner is up,
/// or repeating the paste gesture) or cancelled (via Esc) within this duration
/// is automatically cancelled. This prevents indefinite paste-pending state
/// and provides a bounded UX. Default is 30 seconds; configurable via runtime
/// config.
pub const DEFAULT_PASTE_CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Maximum time presentation defers frames while synchronized updates
/// (`DECSET 2026`, CTX-0380) are active.
///
/// The contour/iTerm2 synchronized-output proposal leaves the abort bound
/// to the terminal; Microsoft Terminal and the ansicode reference both use
/// ~100 ms and the spec notes "a too short timeout ... won't be worse than
/// having no synchronized output at all". When the application never sends
/// the reset, the latest state still commits at this bound so a hung or
/// buggy process can never stall presentation indefinitely.
pub const SYNC_UPDATE_DEFER_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

/// Hard upper bound on a continuously streaming synchronized-update burst
/// (`DECSET 2026`, issue #3122).
///
/// While the embedder actively consumes PTY bytes inside an open `?2026h`
/// batch (`Runtime::note_present_input`), each read extends the 100 ms idle
/// timeout ([`SYNC_UPDATE_DEFER_TIMEOUT`]) so a multi-megabyte TUI redraw
/// (`writePrepend` during expand/collapse or panel switch) is not torn mid-
/// scroll at 100 ms. This 1,000 ms ceiling (matching Ghostty's 1 s
/// synchronized-output timeout) bounds the total hold even under a runaway
/// continuous producer.
pub const SYNC_UPDATE_MAX_DEFER_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(1000);

/// Upper bound on how long presentation may be held for PTY output to go
/// quiet (bitty#2486, [`Runtime::set_present_settle`]).
///
/// A full-screen TUI writes one screen repaint per logical frame, but the tty
/// delivers it as several reads. Presenting between them commits a
/// half-applied selector (an old row beside its replacement), which reads as
/// ghosting or flicker under rapid cursor movement. The settle gate holds a
/// dirty present until the stream has been quiet for the configured window,
/// so the whole repaint applies before the frame snapshot is taken.
///
/// Continuous producers (a `yes` flood, a streaming log) must still present:
/// past this bound since the burst began, the latest state commits even
/// though bytes keep arriving.
pub const PRESENT_SETTLE_MAX: std::time::Duration = std::time::Duration::from_millis(8);

/// Bounded self-heal cadence for a hidden surface that still retains work
/// (bitty#2830 hypothesis 2).
///
/// The occlusion gate keeps every present off a hidden surface, and a hidden
/// tick deliberately arms nothing, so a reveal edge that never arrives leaves
/// the damage stranded with the loop parked in `ControlFlow::Wait`. One repair
/// attempt per second is far below any cost that matters while hidden and is
/// only armed while damage is retained (an idle hidden window arms nothing).
pub const HIDDEN_REPAIR_INTERVAL_MS: u64 = 1_000;

/// Minimal status flash while a paste pends after the full banner expires
/// (CTX-0192). Bounded, single-line, always `Some` while pending.
///
/// CTX-0369: wording names the confirm gesture in plain language. `Enter`
/// (CTX-1372) or repeating the paste (the chord or right-click gesture that
/// armed the gate) confirms; `Esc` cancels.
pub const PASTE_BANNER_FLASH_TEXT: &str = "Paste pending (Enter to confirm, Esc to cancel)";

/// Plugin-mounted chrome bands per edge (CTX-0890, part of #1431).
///
/// Holds `UiNode` trees mounted by plugins via `bitty.ui.mount(slot, tree)`.
/// Each edge may have multiple bands (one per plugin), stacked from the
/// window edge inward in plugin id byte order (index `0` outermost; see
/// [`band_slots`] for the slot-to-edge policy, CTX-0923). Bands are reserved
/// only when a plugin mounts to that edge; empty = no band.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChromeBands {
    /// Top edge bands (index `0` at the window top, stacking downward).
    pub top: Vec<BandContent>,
    /// Bottom edge bands (index `0` at the window bottom, stacking upward).
    pub bottom: Vec<BandContent>,
    /// Left edge bands (index `0` at the window left, stacking rightward).
    /// Column bands: one content row per root child, width from the scene
    /// (issue #3165).
    pub left: Vec<BandContent>,
    /// Right edge bands (index `0` at the window right, stacking leftward).
    /// Column bands: one content row per root child, width from the scene
    /// (issue #3165).
    pub right: Vec<BandContent>,
}

/// Single band content from one plugin mount (CTX-0890).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandContent {
    /// Owning plugin id.
    pub plugin_id: String,
    /// Accepted slot the block was mounted into (`top`, `bottom`, `left`, or
    /// `right`; see [`band_slots`] for the placement and band-axis policy).
    pub slot: bitty_lua::ui::UiSlot,
    /// Root UiNode tree.
    pub root: bitty_lua::ui::UiNode,
    /// Mount version (incremented on remount).
    pub version: u32,
}

/// Per-frame accounting of one presentation-only overlay paint (issue #2849).
///
/// The presentation surface is bounded like a chrome band: at most
/// `PRESENTATION_OVERLAY_MAX_ROWS` rows and `PRESENTATION_OVERLAY_MAX_BYTES`
/// of row text are admitted per frame, the tail is dropped deterministically,
/// and the accounted totals are recorded here so the frame's work is
/// attributable rather than ambient. Presentation is never grid truth:
/// nothing here reaches the grid, cursor, or scrollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationPaint {
    /// View the surface was painted over (focus-follow binding).
    pub view: bitty_ui::ViewId,
    /// Row count admitted into the frame.
    pub rows: usize,
    /// UTF-8 bytes of admitted row text.
    pub bytes: usize,
    /// Whether the row or byte budget dropped a tail.
    pub truncated: bool,
}

/// One live Core target anchor published to the plugin targeting source
/// (W-29 successor, issue #2253).
///
/// Plain data in window cell coordinates: the runtime never hands plugin code
/// a compositor or PTY handle. `rect` is `None` for a target that exists but
/// has no visible geometry (an inactive workspace).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetAnchorSummary {
    /// Surface kind (`panel` or `workspace` today).
    pub kind: String,
    /// Stable semantic id within `kind`.
    pub id: u64,
    /// Owning workspace id, when workspace-scoped.
    pub workspace: Option<u64>,
    /// Screen region in window cells (`x`, `y`, `width`, `height`).
    pub rect: Option<(u16, u16, u16, u16)>,
}

/// One origin's dormant main-screen image layer while its alternate
/// screen is active (#2442).
///
/// Kitty keeps separate image planes per screen: entering the alternate
/// screen starts with an empty alt plane, and leaving it drops alt images
/// and restores the main plane. The rich registry holds one live layer,
/// so the main entries are detached here at the transition and re-attached
/// on leave. Images (and their wire-id mappings) stay in the shared store
/// under the normal caps; only the tiny placement/prototype descriptors
/// move. `images` snapshots the main plane's stored image ids at the
/// transition (bitty#3161) so the store never evicts a bitmap this dormant
/// layer still owns, including images that were stored but never placed.
#[derive(Default)]
struct KittyAltStash {
    placements: Vec<bitty_rich::KittyPlacement>,
    virtuals: Vec<bitty_rich::KittyVirtualPrototype>,
    images: Vec<bitty_rich::KittyImageId>,
}

/// Bounded retry state after a GPU present failure (issue #2570).
///
/// Hyprland can stop releasing a swap-chain image while a window is hidden;
/// the next acquire then reports `Timeout`/`Outdated`/`Lost`. The failed frame
/// keeps its damage and is retried on a bounded exponential backoff instead of
/// being consumed by an invisible CPU fallback.
#[derive(Debug, Default)]
struct SurfaceRetry {
    /// Consecutive failed presents since the last success.
    failures: u32,
    /// Next retry wake, when a retry is armed.
    deadline: Option<std::time::Instant>,
}

/// Test-only present-failure seam (issue #2570 B1).
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct TestPresentSeam {
    /// Failures still to inject before the next present succeeds.
    pub(crate) failures_left: usize,
    /// Present attempts observed after the backoff gate.
    pub(crate) attempts: usize,
}

pub struct Runtime {
    config: RuntimeConfig,
    parser: Parser,
    state: State,
    pty: Option<Pty>,
    pty_reader: Option<PtyReader>,
    /// Wakeup-pump forwarding receiver (active after [`Runtime::set_pty_waker`]
    /// promotes the direct reader). Bounded [`PTY_FORWARD_CAPACITY_CHUNKS`].
    pty_forward_rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
    /// Forwarder thread handle (joined with [`FORWARDER_JOIN_TIMEOUT`] on
    /// respawn/shutdown/drop; detached only on join timeout).
    pty_forward_handle: Option<std::thread::JoinHandle<()>>,
    /// Readability callback moved (cloned) into the forwarder on promotion.
    pty_waker: Option<PtyWaker>,
    /// Primary reader terminal-state latch (issue #2443).
    ///
    /// Set by the wakeup forwarder (or the direct pump) once the primary
    /// reader reaches EOF / a terminal I/O failure. The embedder keeps a
    /// bounded reap wake armed while this is set and the child is still
    /// unreaped; reset on every primary spawn.
    primary_eof: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pty_writer: Option<PtyWriter>,
    /// Private shell sessions keyed by split-leaf id (CTX-0176). Empty in
    /// single-pane use, where the primary PTY/state path is unchanged.
    pane_sessions: BTreeMap<ViewId, PaneSession>,
    /// Rotating first drain source for [`Runtime::poll_pty`] (#1530): the
    /// primary is source `0`, panes follow in `ViewId` order.
    pty_poll_turn: usize,
    /// Leaf that owns the runtime-global primary grid (CTX-0359).
    ///
    /// The primary PTY/state path is a runtime singleton, but its grid is
    /// painted and typed into through exactly one leaf: the focused leaf at
    /// the moment the primary shell attached (initialized to the default
    /// layout's sole leaf, rebound by [`Runtime::spawn_shell_with_args`]).
    /// A session-less leaf that is not this view never paints the primary
    /// snapshot and never falls back to the primary writer.
    primary_view: Option<ViewId>,
    /// Program + args the primary shell last attached with (CTX-0359).
    ///
    /// [`Runtime::workspace_new`](Runtime::workspace_new) replays this recipe
    /// for the fresh workspace leaf so a new workspace owns a real shell from
    /// its first frame instead of staying session-less. `None` before any
    /// successful [`Runtime::spawn_shell_with_args`] (headless runtimes,
    /// startup spawn failure): the fresh leaf then stays empty and input is
    /// buffered headless, never routed to another workspace's shell.
    primary_spawn: Option<(String, Vec<String>)>,
    pending_input: Vec<u8>,
    pending_input_dropped: u64,
    renderer: GridRenderer<FallbackRasterizer<AnyRasterizer>>,
    surface: Surface,
    gpu: Option<GpuContext>,
    /// Presentation surfaces for admitted *secondary* OS windows
    /// (bitty#1765, slice 2).
    ///
    /// `surface` above is the primary window's swap chain; every additional
    /// window the composition root admits owns one row here, created through
    /// the same `gpu` and presented with the same frame
    /// ([`bitty_render::windows`]). Empty in every single-window and headless
    /// run, where the fan-out costs one `is_empty` check per present.
    window_surfaces: WindowSurfaces,
    /// Cumulative drops of secondary-window surfaces that refused a frame
    /// (bitty#1765, slice 2). Diagnostics only; see
    /// [`Self::window_surface_drops`].
    window_surface_drops: u64,
    /// Off-thread Wayland presenter (bitty#2830).
    ///
    /// `None` keeps the synchronous present path: that is every non-Wayland
    /// platform, every headless/test run, and the pre-attach window. When
    /// `Some`, the real `Surface` and `GpuContext` are owned by the
    /// `bitty-present` worker and `surface` above is a headless mirror that
    /// answers extent/opacity/theme queries without touching the driver.
    presenter: Option<bitty_render::present::Presenter>,
    /// Newest async submission awaiting its worker acknowledgement.
    ///
    /// The frame is committed (generation, allocations, scene report, band
    /// origins, retry state) only when the worker acks `Presented`; a failure
    /// ack arms the #2570 retry and forces a full redraw instead.
    pending_present: Option<self::present::PendingPresent>,
    /// Earliest retry after a failed presenter recovery.
    presenter_retry_at: Option<std::time::Instant>,
    /// [`PresentStats`] of a frame an off-tick presenter-ack drain committed.
    ///
    /// `poll_presenter_acks` (the embedder's pre-tick band hit-test drain) and
    /// the input hot path both drain worker acks outside [`Runtime::tick`], so
    /// the frame they commit is real but has no tick to report it. The stats
    /// are parked here and consumed by the next [`Runtime::tick_at`], which is
    /// the documented cadence: at most one present is reported per tick, and
    /// the tick's own frame wins when both happen (CTX-1788, PR #3109
    /// round-2 F3). Without this the metric was dropped and `presented_frames`
    /// under-counted every ack drained on the pre-tick path.
    offtick_present: Option<PresentStats>,
    /// Workers abandoned by recovery that have not yet exited.
    ///
    /// A late abandoned present can land after the replacement's commit, so
    /// the runtime tracks this count and forces one correcting full repaint
    /// when it returns to zero.
    abandoned_workers_alive: usize,
    /// Next bounded poll while an abandoned worker is still alive.
    abandoned_check_at: Option<std::time::Instant>,
    /// Earliest full GPU reattach attempt after the presenter exhausted its
    /// built-in recovery budgets.
    presenter_reattach_at: Option<std::time::Instant>,
    /// A reattach is required even when no presenter object remains.
    ///
    /// `attach_gpu_async` can fail after consuming the last presenter; this
    /// flag keeps the retry path alive instead of silently staying headless
    /// until restart.
    gpu_reattach_required: bool,
    /// Corrective full repaints requested by a recovery path (diagnostics
    /// evidence): the last abandoned worker exited, or a committed present was
    /// never confirmed by the compositor (bitty#2989).
    ///
    /// The abandoned-worker case is attributed by the paired
    /// [`Self::forced_repaint_owed`] flag and the committed-frame counter; an
    /// unconfirmed present also moves the surface telemetry's
    /// `present_unconfirmed` slot, so the two causes stay distinguishable.
    forced_repaint_requests: u64,
    /// A corrective repaint is owed and the next submitted frame carries it.
    forced_repaint_owed: bool,
    /// Corrective frames committed after the last abandoned worker exited.
    ///
    /// This is the attributable evidence [`Self::forced_repaint_requests`]
    /// cannot provide: an abandoned worker's own late present is never
    /// committed, so only a frame submitted to satisfy the request counts.
    forced_repaint_commits: u64,
    /// Embedder wake callback, forwarded to the presenter so an ack wakes
    /// the event loop immediately instead of waiting for a timer.
    present_waker: Option<bitty_render::present::PresentWake>,
    /// Successful inspect-snapshot publications (diagnostics/test evidence
    /// that the async commit reaches the same publication boundary as the
    /// synchronous present path).
    inspect_publishes: std::sync::atomic::AtomicU64,
    cold_queue: ColdQueue,
    /// Lock-free gauges published for the process hang watchdog (bitty#2830).
    ///
    /// The monitor thread reads only these atomics; it never borrows runtime
    /// state, so reporting a wedged main thread cannot deadlock against it.
    hang_gauges: Arc<HangGauges>,
    plugin_host: PluginHost,
    /// Native-component host (CTX-1361, bitty#2254).
    ///
    /// `None` is fail-closed: no component can be spawned or requested until
    /// the composition root installs a host via
    /// [`Runtime::install_component_host`]. The host owns the only
    /// [`crate::component::ComponentBroker`] and every recorded child, and
    /// [`Runtime::shutdown_with_timeout`] stops them gracefully.
    component_host: Option<crate::component::ComponentHost>,
    /// Component events polled by `tick_at` and not yet taken by the
    /// embedder (CTX-1361 F5). Bounded; oldest dropped first.
    component_events: std::collections::VecDeque<crate::component::BrokerEvent>,
    /// Events dropped from the bounded component delivery queue.
    component_events_dropped: u64,
    last_presented_generation: u64,
    /// Per-leaf retained present primitives, keyed by visible [`ViewId`]
    /// (CTX-0386).
    ///
    /// The present compositor clears the surface every frame, so a leaf that
    /// produced no damage still contributes its retained complete draw list.
    /// A leaf re-renders only when its own origin's damage ring advanced;
    /// per-origin generation consumption lives on the primary scalar above
    /// and on `PaneSession::last_presented_generation`. Invalidated
    /// wholesale by any full-frame invalidation and by a glyph-atlas
    /// exhaustion reset. Entries are pruned to the visible allocation set
    /// after every presented frame. See `runtime::present`.
    presented_leaf_frames: std::collections::BTreeMap<ViewId, self::present::PresentedLeaf>,
    /// Installed scene host (CTX-1630 / OQ-051).
    ///
    /// The composition root installs a shared handle to the same
    /// [`PanelRuntime`](crate::registry::PanelRuntime) that owns the panel
    /// scene slots; the present loop asks it for each visible leaf's
    /// leaf-clipped paint list. `None` is fail-closed: no leaf paints a
    /// scene and the grid path is unchanged. The handle is shared with the
    /// plugin services (`bitty.ui.mount`/`ui.update` attach through it), so
    /// this is the one scene store, never a second one (CTX-1641).
    scene_host: Option<std::rc::Rc<std::cell::RefCell<crate::registry::PanelRuntime>>>,
    /// Installed app-level zoom owner for a presented layer's `Fullscreen`
    /// mode (bitty#2388, CTX-1936).
    ///
    /// The composition root installs the host application's zoom owner — the
    /// one state the `toggle_zoom` gesture drives — when it wires the panel
    /// surface, so a presented layer's `Fullscreen` rides the real
    /// backup/proxy capture instead of a bare leaf stamp that paints exactly
    /// like the mode it replaced. `None` (every headless runtime, `--safe`,
    /// plugin-less runs) keeps the mode failing closed with the typed
    /// [`PanelError::ContentPresentationUnsupported`](crate::registry::PanelError::ContentPresentationUnsupported),
    /// the refusal that predates this seam. The owner holds only its own zoom
    /// state: every call receives the `&mut Runtime` the mode gate already
    /// owns, so no second runtime handle exists.
    fullscreen_owner: Option<std::rc::Rc<dyn self::panel_content::PanelFullscreenOwner>>,
    /// Per-window tab projection host (CTX-1836, bitty#3169).
    ///
    /// Holds the Core tab verbs' only host state: the installed
    /// [`bitty_ui::TabSet`], projected lazily from the live panel set by the
    /// first tab request. `Runtime::tab_apply` is the single mutation path and
    /// it installs only state a [`bitty_ui::TabCommit`] committed, so nothing
    /// else in the runtime reads or writes a tab projection. Hosting and
    /// painting a strip is a separate slice, so this field is inert until a
    /// ctl or keymap request arrives.
    tabs: self::tabs::TabHost,
    /// Report of the panel sweep the most recent workspace close ran
    /// (OQ-084 C.9).
    ///
    /// `None` until a workspace close meets an installed panel host. The
    /// report is the FS-4-style evidence for that close: one
    /// [`registry::PanelDisposalRecord`](crate::registry::PanelDisposalRecord)
    /// per disposed panel, the per-panel outcomes, and any panels the sweep
    /// refused or never attempted. It is diagnostics only — the close itself
    /// never fails because of it.
    last_workspace_panel_disposal: Option<crate::registry::WorkspaceDisposeReport>,
    /// Scene revision consumed by the last presented frame (CTX-1641).
    ///
    /// `PanelRuntime::scene_revision` bumps on every attach/detach/dispose;
    /// a mismatch at tick time forces one frame, so a plugin mount on a quiet
    /// grid cannot wait for unrelated grid damage.
    presented_scene_revision: u64,
    /// Retained scene primitives per visible leaf (CTX-1630).
    ///
    /// A refused paint re-emits the previous primitives for an unchanged
    /// surface/clip/fade/atlas epoch, so a refused revision never clears the
    /// visible scene. Dropped on detach, geometry drift, atlas reset, and
    /// when the leaf leaves the visible allocation set.
    presented_scene_frames: std::collections::BTreeMap<ViewId, self::scene_present::RetainedScene>,
    /// Scene diagnostics for the last presented frame (CTX-1630).
    scene_frame: self::scene_present::SceneFrameReport,
    /// Cumulative typed scene paint refusals (CTX-1630).
    scene_paint_refusals: u64,
    /// Last typed scene paint refusal, for attribution (CTX-1630).
    last_scene_paint_refusal: Option<bitty_render::scene::ScenePaintError>,
    /// Cumulative accessibility refusals for scene text (CTX-1630).
    scene_a11y_refusals: u64,
    /// Per-leaf geometry syncs skipped because the panel presented a GUI
    /// content layer (bitty#2388 "geometry frozen while hidden").
    ///
    /// Monotonic and saturating. Counts the freeze gate firing, never a resize:
    /// while a layer is presented the `LogicalRect -> PTY` step is not entered
    /// at all, which is why the counter and the frozen `TIOCGWINSZ` are read
    /// together as the absence proof.
    content_geometry_freezes: u64,
    /// Restore resizes issued by [`Runtime::release_panel_content`]
    /// (bitty#2388 "exactly one resize on restore").
    ///
    /// At most one per release, and only when the leaf's current content rect
    /// differs from the rect frozen at present time.
    content_restore_resizes: u64,
    /// Keys swallowed while the focused panel presented GUI content
    /// (bitty#2388 "input ownership").
    ///
    /// A swallowed key is counted and dropped: it is never encoded and never
    /// reaches the PTY. The owner-polled queue is a later slice, so no key is
    /// retained anywhere.
    content_input_swallowed: u64,
    /// Bytes dropped because the focused panel presented GUI content
    /// (bitty#2388 "input ownership", bitty#3250 R2).
    ///
    /// Paste, IME commit, and every programmatic write share the one
    /// `push_input_bytes` router, so this counter is the observable half of
    /// "no byte reaches the displaced terminal while its panel presents a
    /// layer": the counter moves and the transport buffer stays empty.
    content_input_dropped_bytes: u64,
    /// Layers presented through the plugin-facing `bitty.ui.panel.*` surface,
    /// keyed by the host-derived handle the caller holds (bitty#2388,
    /// CTX-1909).
    ///
    /// This map is the *plugin* half of a presented layer: the Core record
    /// ([`crate::registry::PresentedPanelContent`]) owns the swap and the
    /// restore, while this row owns the owner identity and the recorded
    /// placement hint the Core record deliberately does not carry. A handle is
    /// minted here, never supplied by the plugin, and it dies with its entry on
    /// release, at the presenting generation's end, or when the Core record it
    /// names is gone.
    ui_panel_layers: std::collections::BTreeMap<i64, UiPanelLayerRecord>,
    /// Next `bitty.ui.panel` handle. Monotonic and never reused, so a released
    /// handle can never address a later layer (the same rule the Core token
    /// follows).
    next_ui_panel_handle: i64,
    /// Core-owned bounded key queue of each presented layer, keyed by the same
    /// host-derived handle (bitty#2388 D7, CTX-1911).
    ///
    /// Written only on the input path ([`Runtime::capture_panel_content_key`]),
    /// drained only by `bitty.ui.panel.poll`
    /// ([`Runtime::ui_panel_poll`]), and dropped with its layer by every
    /// release path. It carries bounded key text and never a PTY, a terminal
    /// snapshot, or a plugin callback.
    ui_panel_input: std::collections::BTreeMap<i64, PanelContentInputQueue>,
    /// Bounded `panel.content.*` observations awaiting the cold-path drain
    /// (bitty#2388 D8, CTX-1911).
    ui_panel_events: std::collections::VecDeque<PanelContentEvent>,
    /// Observations dropped by [`Self::ui_panel_events`]'s drop-oldest bound
    /// since the runtime was created (bitty#2388 D8, CTX-1911).
    ///
    /// The buffer is runtime-wide, so the count is runtime-wide and saturating:
    /// one observation over the bound must never leave the buffer unaccounted
    /// for. Readable through [`Runtime::ui_panel_events_dropped`]; the
    /// per-layer count is the poll result's `dropped`.
    ui_panel_events_dropped: u64,
    /// Remembered releases of ended handles, so an owner's next `poll` can
    /// read `released` plus the reason instead of a bare refusal
    /// (bitty#2388 `poll` result shape).
    ui_panel_released: std::collections::BTreeMap<i64, UiPanelReleaseRecord>,
    /// Consecutive frames dropped because the overlay phase reset the glyph
    /// atlas after the leaf pass planned its slots (issue #1409, CTX-0797).
    ///
    /// Bounds the rejection path so a working set that never fits one atlas
    /// epoch still presents instead of starving the window. Reset on the first
    /// epoch-consistent frame. See `runtime::present::reject_stale_atlas_frame`.
    stale_atlas_frame_rejects: u8,
    pending_full_redraw: bool,
    /// Present-only redraw arming (issue #2573): forces one frame without
    /// invalidating the retained per-leaf primitives.
    ///
    /// Drag gestures move a paint-only preview: solver geometry, grids, and
    /// PTY winsizes are unchanged, so a full leaf re-render would re-examine
    /// every visible cell for no pixel gain. This flag lets the present path
    /// emit the moved frame from retained primitives while still committing
    /// a frame even when no origin advanced. Cleared with the full flag on
    /// every consumed frame; a full invalidation always wins when both are
    /// armed.
    pending_paint_redraw: bool,
    /// Minimum interval between presented frames (CTX-1231, #2093).
    ///
    /// Present-latest coalescing: when dirty ticks arrive faster than this
    /// interval, intermediate frames are dropped with damage retained and
    /// only the latest state presents. `ZERO` (default) preserves the
    /// pre-CTX-1231 behavior: every dirty tick presents.
    min_present_interval: std::time::Duration,
    /// Wall clock of the last presented frame, if any (CTX-1231).
    ///
    /// Stamped only by ticks that actually present (`tick_at` returning
    /// `Some`); deferred, idle, and rejected ticks leave it unchanged, so
    /// the pacing gate measures real present cadence, never skipped work.
    last_present_at: Option<std::time::Instant>,
    /// Frames dropped by the coalescing gate with damage retained
    /// (CTX-1231). Monotonic, saturating; headless burst-load accounting.
    presents_coalesced: u64,
    /// Whether the last dirty tick was deferred by the gate (CTX-1231).
    ///
    /// Set on defer, cleared by `mark_frame_presented` (every path that
    /// consumes damage). While set, `present_coalescing_deadline` arms the
    /// app wake so a quiet window still presents the latest frame on time.
    coalesced_pending: bool,
    /// Wake deadline of the deferred frame, if any (CTX-1231, bitty#2486).
    ///
    /// The later of the cadence and PTY-quiescence opening times computed on
    /// the deferring tick; `present_coalescing_deadline` reports it so the
    /// embedder can arm one wait instead of polling. Stored rather than
    /// recomputed: the settle gate also needs the burst start to apply its
    /// [`PRESENT_SETTLE_MAX`] cap.
    coalesced_deadline: Option<std::time::Instant>,
    /// PTY-quiescence settle window for presentation (bitty#2486).
    ///
    /// `ZERO` (default) presents on every dirty tick, unchanged. A non-zero
    /// window holds a dirty present until PTY input has been quiet for this
    /// long (bounded by [`PRESENT_SETTLE_MAX`] since the burst began), so a
    /// multi-read screen repaint is applied whole before the frame snapshot
    /// is taken. See [`Runtime::set_present_settle`].
    present_settle: std::time::Duration,
    /// Arrival time of the most recent PTY output consumed by the embedder,
    /// if any (`Runtime::note_present_input`). Cleared on every present.
    settle_input_at: Option<std::time::Instant>,
    /// Arrival time of the first byte in the current PTY output burst,
    /// cleared on every present (the [`PRESENT_SETTLE_MAX`] cap base).
    settle_burst_at: Option<std::time::Instant>,
    /// Last presented View frames (CTX-0228, decoration-aware CTX-0294).
    ///
    /// Geometry-only layout changes (tree edits via `layout_mut`,
    /// `reflow_layout`, split/zoom, decoration config) must force a full
    /// present even when no PTY bytes advanced the generation. `tick`
    /// compares the current decorated physical frames against this snapshot;
    /// any difference forces the full per-leaf path. Updated on every present
    /// (and on empty-layout idle so a frameless tree does not spin).
    last_presented_allocations: Vec<layout_focus::PresentFrame>,
    /// Focused view at the last present (CTX-0228).
    ///
    /// Cursor/focus moves change which pane paints the cursor even when
    /// allocations and generations are identical, so a focus change also
    /// forces a full present. Updated alongside the allocations.
    last_presented_focus: Option<ViewId>,
    /// Mounted band identity at the last *presented* frame (CTX-0946 C2,
    /// CTX-1332 C-D4/F7).
    ///
    /// Compared per tick against [`band_host`](self::band_host) identity so a
    /// plugin mount/update/unmount, an edge move at an unchanged version, or
    /// a replacement mount whose version restarts at 1 presents on a quiet
    /// grid. Unlike the older version triple this includes the band edge and
    /// the captured origin. Assigned only on the eligible presentation
    /// boundary: a no-draw/bookkeeping path publishes nothing clickable.
    last_presented_bands: Vec<band_host::BandFrameIdentity>,
    cols: usize,
    rows: usize,
    layout: LayoutNode,
    focus: Focus,
    /// Named workspace slots (CTX-0257 entry): stashed layout + focus per
    /// workspace; the live `layout`/`focus` above mirror the active slot.
    /// At least one slot always exists; see `runtime::workspaces`.
    workspaces: Vec<WorkspaceSlot>,
    /// Next slot `WorkspaceId` raw value (OQ-084 B-2).
    ///
    /// Monotonic and not reused except at `u64` exhaustion: a closed
    /// workspace's id is not handed to a later slot, so a stale panel
    /// attribution cannot land in a live bucket.
    /// [`Runtime::mint_workspace_id`] is the only writer.
    next_workspace_id_raw: u64,
    /// Active workspace index into `workspaces` (display is 1-based).
    active_workspace: usize,
    /// MRU workspace indices, active fronted, each live index exactly once.
    workspace_mru: std::collections::VecDeque<usize>,
    /// Named cross-workspace scratchpad slots (issue #3205; CTX-0954 origin).
    ///
    /// Each occupied slot owns one detached leaf. A shown slot composites as a
    /// `Float` overlay over the active workspace and survives workspace
    /// switches; a hidden slot parks the same `ViewId`, so the pane/plugin
    /// session keyed by it stays alive. The store never enters the layout
    /// solver. Occupancy is exposed to plugins through
    /// [`Runtime::workspace_summaries`] (count + presence on every row, under
    /// the existing `workspace.read` grant).
    scratchpads: Scratchpads,
    /// Window-global pinned floating panels (CTX-1077, issue #1757).
    ///
    /// Holds every pinned leaf detached from the live layout; pinned leaves
    /// never enter the layout solver and survive workspace switches. The
    /// present path composites them over the active scene at
    /// [`OverlayTier::Float`](bitty_ui::OverlayTier::Float), painted after
    /// same-tier mode-floating leaves in stable pin order.
    pinned: PinnedStore,
    /// Alt+drag re-anchor offsets for pinned leaves (CTX-1081).
    ///
    /// A pinned leaf has anchored (container-derived) present geometry with
    /// no stored position to move, so an Alt+drag accumulates its cell delta
    /// here instead of in the layout tree. The present path adds the offset
    /// to the anchored bounds (clamped into the container); the drop keeps
    /// it, so the drop point becomes the new anchor. Keyed by [`ViewId`];
    /// bounded by the live-leaf population (one entry per pinned leaf at
    /// most). Dropped on unpin: unpin returns the panel to the active
    /// workspace with default anchored geometry. Presentation-only: never
    /// grid truth.
    pinned_offsets: std::collections::HashMap<ViewId, (i32, i32)>,
    /// Workspace-local detached floating panels for the active workspace
    /// (CTX-1147, issue #1975).
    ///
    /// Holds every leaf floated out of the live layout; detached leaves
    /// never enter the layout solver. Stashed into the outgoing workspace
    /// slot on every switch and loaded from the incoming slot, so floats
    /// stay with their workspace (unlike the window-global pinned store).
    /// The present path composites them over the active scene at
    /// [`OverlayTier::Float`](bitty_ui::OverlayTier::Float), painted before
    /// pinned leaves in detach order.
    floats: FloatStore,
    /// Alt+drag re-anchor offsets for detached floats (CTX-1147).
    ///
    /// Mirrors `pinned_offsets`: a detached float has anchored
    /// (container-derived) present geometry with no stored position to
    /// move, so an Alt+drag accumulates its cell delta here instead of in
    /// the layout tree. Window-global keyed by [`ViewId`] (ids are unique
    /// across slots, so no stash/load is needed); bounded by the live-leaf
    /// population. Dropped on restore: restore re-inserts a fresh split
    /// with default geometry. Presentation-only: never grid truth.
    float_offsets: std::collections::HashMap<ViewId, (i32, i32)>,
    /// Corner/edge resize sizes for anchored overlays (issue #2945).
    ///
    /// Pinned and detached floats derive their present geometry from
    /// [`Runtime::pinned_anchor`]/[`Runtime::float_anchor`] (a centered
    /// container share plus the cascade), so a free-rect resize has nowhere to
    /// land in the layout tree. An Alt+corner/edge drag therefore stores the
    /// resized cell extent here, keyed by [`ViewId`] (ids are unique across the
    /// pinned store and every workspace float store, so one map serves both
    /// families). The anchors read it back and recompute the permitted origin
    /// ranges from it, so a resized panel still cannot leave the container.
    /// Bounded by the live-leaf population; dropped on unpin/restore/discard,
    /// exactly like the re-anchor offsets. Presentation-only: never grid
    /// truth (leaf Views and PTY winsize follow the composited frame).
    anchored_sizes: std::collections::HashMap<ViewId, (u16, u16)>,
    /// Monotonic high-water mark of every [`ViewId`] ever installed in a
    /// layout (CTX-0536, issue #923).
    ///
    /// `next_view_id_global` allocates above this mark rather than above the
    /// live maximum, so an id retired by a leaf/workspace close is never
    /// re-handed while a stale handle (session, snapshot, focus MRU, ctl
    /// reply) could still resolve it. Raised at every layout install; never
    /// lowered. Starts at the default leaf id `1`.
    view_id_high_water: u64,
    /// Pending per-pane session restores (CTX-0393): scrollback + cwd for
    /// session-less leaves, drained into the fresh grid by the next
    /// successful spawn of each leaf. Keyed by [`ViewId`]; bounded by the
    /// session decode caps. Never logged (may hold sensitive text).
    session_pending: BTreeMap<ViewId, session::PendingPaneRestore>,
    /// Captured `OSC 7` cwd for the restored primary owner, if the leaf was
    /// session-less at apply time (CTX-0585, M1-25): the split path seeds the
    /// spawn cwd from `session_pending`, but the primary restart path spawns
    /// through `spawn_shell_with_args`, which must consult this slot too.
    /// Keyed and cleared exactly like `session_pending`; never logged.
    session_primary_cwd: Option<(ViewId, String)>,
    /// Whether a session restore populated this runtime (CW-15): set by a
    /// successful `apply_session_snapshot`, read by startup pane spawn to
    /// respawn only attached leaves. Count-only in logs.
    session_restored: bool,
    /// Injected durable-commit backend for session save/restore (W-146):
    /// the application wiring installs the storage-backed implementation;
    /// `None` (tests, backend-absent runs) fails every durable path closed
    /// without touching the filesystem.
    session_backend: Option<std::sync::Arc<dyn session::SessionFileBackend>>,
    /// Persistence policy the panel step of a session restore plans records
    /// under (bitty#3239 row 14). Defaults to
    /// [`bitty_ui::PersistencePolicy::Ephemeral`], the fail-safe outcome while
    /// the persistence contract is open: restart re-mints identity.
    panel_restore_policy: bitty_ui::PersistencePolicy,
    /// Panel records the next session restore applies, in restore order.
    ///
    /// Configured by the composition root; empty by default, which makes the
    /// panel step a no-op and leaves every pre-existing restore path unchanged.
    panel_restore_inputs: Vec<panel_restore::PanelRestoreInput>,
    /// Port that answers what drives a persisted record (bitty#3243).
    ///
    /// Installed at the panel-host install
    /// ([`Runtime::install_shared_scene_host`](Runtime::install_shared_scene_host)),
    /// which in the shipped order runs *after* the session restore — that is why
    /// a restore defers its panel step instead of deciding it. The plugin host
    /// owns which plugin is installed for a record, so Core asks rather than
    /// deriving it. The shipped state of a runtime that installed a panel host
    /// is `Some(HostProviderDriverSource)` over that host; an unset port (a
    /// runtime with no host, or one whose composition root has not installed it
    /// yet) answers every decoded record as a missing driver, and its container
    /// comes back with the `unloaded` placeholder instead of the panel
    /// disappearing.
    panel_restore_driver_source: Option<std::rc::Rc<dyn panel_restore::PanelRestoreDriverSource>>,
    /// Whether the last restore's panel records are waiting for a panel host.
    ///
    /// A restore that finds no host defers its panel step instead of dropping
    /// every record; installing the host commits it. Read through
    /// [`Runtime::panel_restore_pending`].
    panel_restore_pending: bool,
    /// What the last successful restore did with those records (ids, keys,
    /// titles, and bounded outcomes only — never panel content).
    panel_restore_report: panel_restore::PanelRestoreReport,
    /// Pending kill-confirm close arm, if any (never silent kill).
    pending_ws_close: Option<PendingWsClose>,
    /// CTX-0979: Core draws no workspace display (Hyprland-style). No
    /// workspaceline visibility or bar-edge state lives here; workspace
    /// state is memory-only and the bar plugin owns presentation.
    /// Plugin-mounted chrome bands per edge (CTX-0890, part of #1431).
    ///
    /// Populated from `PluginRuntime::ui_blocks()` each tick after plugin
    /// runtime tick, before present. Bands are reserved for plugins that
    /// mount `UiNode` trees to the band slots via `bitty.ui.mount(slot,
    /// tree)`: `top`/`bottom` are row bands and `left`/`right` are column
    /// bands (issue #3165).
    /// Empty edges reserve no band. The
    /// container rect is computed from window_cells minus all reserved bands.
    /// Presentation-only: never grid truth.
    chrome_bands: ChromeBands,
    /// Core-hosted focusable-overlay surface (CTX-0943, W-28 follow-up).
    ///
    /// Populated from `PluginRuntime::ui_blocks()` each tick while the
    /// transient input capture holds (the owner's `overlay`-slot block).
    /// `None` with no capture, so the present path is byte-identical to the
    /// pre-overlay frame. Presentation-only: never grid truth.
    plugin_overlay: Option<BandContent>,
    /// Presentation-only overlay surface (CTX-1431, `bitty` #2406).
    ///
    /// Populated from the plugin runtime's live presentation session each
    /// tick. Paint-only and non-modal: no hit-testing, no pointer capture, no
    /// input routing, and never the modal authority. Painted below the
    /// focusable capture surface and above the chrome bands, centered on the
    /// focused view and clipped to its frame. `None` with no session.
    presentation_overlay: Option<BandContent>,
    /// Presentation-only overlay paint accounting for the last presented
    /// frame (issue #2849): rows and bytes admitted under the band-like
    /// budget, plus whether a tail was dropped. `None` when the last frame
    /// painted no presentation surface.
    presentation_overlay_paint: Option<PresentationPaint>,
    /// Present-time target annotation batch (W-29 successor, issue #2253).
    ///
    /// Populated from `PluginRuntime::target_annotations()` each tick and
    /// painted as one bounded overlay layer. Presentation-only: never grid
    /// truth and never an input authority. `None` with no active session.
    target_annotations: Option<std::rc::Rc<bitty_ui::HintAnnotationLayer>>,
    /// Stable panel target identities (issue #2253): one [`bitty_ui::PanelId`]
    /// per hosted leaf, assigned on first sight and preserved across moves,
    /// rebalances, and workspace switches. The raw compositor `ViewId` never
    /// leaves as a target; this map is the translation. Bounded by the live
    /// window panel set and pruned when a leaf retires.
    panel_target_ids: std::cell::RefCell<BTreeMap<ViewId, bitty_ui::PanelId>>,
    /// Monotonic panel target identity issuer (never reuses a value).
    next_panel_target_raw: std::cell::Cell<u64>,
    /// Full window grid in cells. The layout `container` is this rect minus
    /// the budgeted plugin bands; resize and the `set_window_cells` seam
    /// set it.
    window_cells: UiRect,
    /// Adaptive panel creation mode (Spiral default, Balanced, Dwindle,
    /// BisectLargest).
    panel_layout_mode: PanelLayoutMode,
    /// Spiral continuation (`created leaf`, next phase) for
    /// [`PanelLayoutMode::Spiral`] (issue #2528).
    ///
    /// Continues the clockwise rotation only while the created leaf stays
    /// focused; a survivor after a close or any other active pane reads
    /// phase 0 (Right), so the split direction never reverses from a stale
    /// leaf count.
    panel_spiral: Option<(ViewId, u8)>,
    /// Declarative panel spawn rules in first-match-wins order (CTX-1080).
    ///
    /// Empty by default; set from the effective `panel_rules` by the app
    /// layer. Consulted at PTY spawn and view initialization; empty means
    /// no rule applies and spawn behavior is unchanged.
    panel_spawn_rules: Vec<bitty_config::panel_rules::PanelSpawnRule>,
    /// Panel-overlay modal bit (CTX-0482, issue #763).
    ///
    /// Presentation-only authority fed by the panel overlay integration
    /// from [`bitty_ui::panel::OverlayManager::modal_active`] (see
    /// [`Runtime::set_overlay_modal_active`]). `false` while no panel
    /// overlays are live; the app's capture predicate reads it through
    /// [`Runtime::overlay_modal_active`].
    overlay_modal_active: bool,
    /// Own IPC socket path for PTY `BITTY_SOCKET` injection (CTX-1117,
    /// issue #1900).
    ///
    /// `None` until the embedder stores the early-resolved path (same
    /// `SocketEnv` + `None` uid as the servo, so the later bind lands on the
    /// same path); headless never stores. When `Some`, spawn paths inject it
    /// via an explicit `PtyBuilder` override unless an outer `BITTY_SOCKET`
    /// is already present (inherit wins; see
    /// `bitty_pty::bitty_socket_inject_value`). Advisory only, never a
    /// credential; precedence `--socket` > `--instance` >
    /// `BITTY_SOCKET`/`BITTY_INSTANCE_ID` > exactly-one-live is unchanged.
    ipc_socket_path: Option<String>,
    /// CW live present state (CTX-0700): caller-owned fold projection
    /// and cross-panel hint engine.
    ///
    /// Headless, bounded, presentation-only. The grid, scrollback, PTY, and
    /// GPU are never touched through these fields; they feed the
    /// [`crate::cw_present`] live path via `runtime::cw_live`.
    cw_fold: bitty_rich::blocks::FoldState,
    cw_hints: crate::cw_present::CwHintEngine,
    /// Live hint interaction: armed batch plus per-keystroke operator/label
    /// accumulation (CTX-0723, #981). The app arms on the Leader chord and
    /// feeds operator/label letters; dispatch disarms.
    cw_hint_session: bitty_rich::hints::HintSession,
    cw_hint_operator: Option<char>,
    cw_hint_label: String,
    container: UiRect,
    clipboard: Clipboard,
    /// The single live selection and the `View` that owns it (CTX-0803,
    /// DEC-0078 D1, issues #1476/#1433).
    ///
    /// `None` means no selection exists. `Some` always carries an owner, so
    /// an owner-less selection is not representable: the anchor, the focus,
    /// the drag pin, and the drag flag can never drift apart from the grid
    /// they address. Pressing in another `View` replaces the selection
    /// (exactly one live selection); per-`View` persistent selections are
    /// deferred, and this shape makes moving to a `ViewId`-keyed map a
    /// mechanical change.
    ///
    /// Every write goes through the helpers in `runtime::selection`; every
    /// read resolves the owner's grid through
    /// [`Runtime::selection_owner_state`](crate::Runtime) and fails closed
    /// when the owner is no longer a live leaf of the active layout.
    selection_state: Option<selection::SelectionState>,
    /// Armed pointer-drag edge auto-scroll (issue #2470).
    ///
    /// `Some` only while a selection drag's pointer sits in the top or bottom
    /// painted row and the owner still has room to scroll in that direction.
    /// One bounded one-line step runs per
    /// [`selection::SELECTION_AUTOSCROLL_INTERVAL`], and the embedder arms a
    /// wake at [`Runtime::selection_autoscroll_deadline`] so a stationary
    /// pointer keeps extending the selection under `ControlFlow::Wait`.
    selection_autoscroll: Option<selection::SelectionAutoscroll>,
    /// Bounded multi-click tracker for word/line selection (CTX-0385).
    ///
    /// `O(1)` state (last press time, cell, button, count); the runtime is
    /// the authority — the wire [`bitty_platform::MouseEvent::click_count`]
    /// is advisory and recomputed here from press time and cell.
    click_tracker: ClickTracker,
    /// Click count of the last left press (`1..=3`, CTX-0385).
    ///
    /// Extension point for copy-mode (CTX-0384) and search UI (CTX-0383):
    /// they read the gesture kind via [`crate::Runtime::selection_kind`]
    /// and this count without touching the tracker.
    last_click_count: u8,
    /// Keyboard copy-mode state (CTX-0384, issue #640; policy retired by
    /// W-144, CTX-0937).
    ///
    /// W-144 parked (owner: W-01): `None` in normal operation (copy mode can
    /// no longer activate; entry retired with the policy). The flag, the
    /// transient readouts, and the release hook stay so `input.rs` modal
    /// routing plus the `selection` lifecycle funnels keep working until
    /// input capture lands. Bounded `O(1)` state; see `runtime::copy_mode`.
    copy_mode: Option<crate::runtime::copy_mode::CopyModeState>,
    /// View whose grid the active copy mode walks (CTX-0805, #1478).
    ///
    /// Bound to the focused View on entry and cleared on exit, so a focus
    /// change mid-session never retargets the cursor onto another grid.
    /// `Some` exactly while `copy_mode` is `Some`; a bound View that loses
    /// its live grid ends copy mode (fail closed).
    copy_mode_view: Option<ViewId>,
    /// Scrollback search overlay open flag (CTX-0383, issue #639; policy
    /// retired by W-144, CTX-0937).
    ///
    /// W-144 parked (owner: W-01): `false` in normal operation (the overlay
    /// can no longer open; entry retired with the policy). The flag, the
    /// transient readout, and the release hook stay so `input.rs` modal
    /// routing plus the `selection` lifecycle funnels keep working until
    /// input capture lands. Bounded `O(1)` flag; the query heap stays
    /// `<=256` bytes and matches `<=1000`. See `runtime::search_mode`.
    search_mode: bool,
    /// View whose grid `search_state` was computed against (CTX-0805,
    /// #1478).
    ///
    /// Set to the focused View when a search starts (`search_set`) and
    /// cleared with the search. Matches are
    /// buffer rows of exactly this grid, so refresh, reveal, highlights, and
    /// the live selection they drive all address it, even if focus moves.
    search_view: Option<ViewId>,
    /// Result-set generation for the View-bound search (CTX-0936, W-143c).
    ///
    /// Bumped on every result-set replacement (`search_set`, `search_refresh`,
    /// `search_clear`, and the PTY-driven auto-refresh). [`SearchResultHandle`]
    /// captures this counter; a handle whose generation no longer matches
    /// fails closed with a typed `Stale` outcome instead of addressing a
    /// replaced result set. Navigation (`next`/`prev`/`advance`) does not bump
    /// it: moving the current index preserves the set. `O(1)` state; wrap is
    /// practically unreachable and still fail-safe (equality fencing only).
    search_result_generation: u64,
    /// Active overlay-scrollbar thumb drag (CTX-0181).
    ///
    /// Press+move on the painted thumb scrolls the focused view through the
    /// existing [`View::scroll_by`] (no scroll-semantics change). `None`
    /// when no drag is active; cleared on release and when the cursor leaves
    /// the window. Presentation-only: never grid truth.
    scrollbar_drag: Option<ScrollbarDrag>,
    /// Whether the cursor has left the window since the last motion event
    /// (CTX-0181 `auto` disengagement; issue #2480 pointer shape).
    ///
    /// Set on `CursorLeft`, cleared on the next `CursorMoved`. Tracked
    /// separately from the shared `last_cursor` so the selection/mouse path
    /// keeps its meaning while the auto-hide thumb provably disengages and
    /// the pointer shape can fall back to the platform arrow outside the
    /// window. Read through [`Runtime::cursor_inside_window`].
    cursor_left_window: bool,
    /// Whether the next `CursorMoved` is the entry re-sync winit synthesizes
    /// right after `CursorEntered` (issue #2787).
    ///
    /// `wl_pointer.enter` pushes `CursorEntered` plus one `CursorMoved` at the
    /// pointer's current position even when the pointer did not move, so the
    /// surface re-appearing under a stationary pointer (a Hyprland workspace
    /// switch-back) would otherwise look like motion and move keyboard focus
    /// through hover activation. Set on `CursorEntered`, consumed by the next
    /// motion event; that move still updates the pointer position, the
    /// scrollbar, and the hover visuals, but never the focus owner.
    cursor_entry_pending: bool,
    /// Whether the scrollbar painted on the last present (CTX-0181).
    ///
    /// Compared on cursor moves so `auto` hover/proximity transitions
    /// repaint exactly once instead of presenting on every motion event.
    scrollbar_visible: bool,
    /// Active Alt+drag floating-pane move (CTX-0260).
    ///
    /// Alt+Left-press on a floating overlay grabs it; motion offsets the
    /// overlay bounds. Tiled leaves fail soft here (the Mod tiled-drag path
    /// owns them, issue #1694). `None` when no drag is active; cleared on
    /// release and when the cursor leaves the window. Presentation-only:
    /// never grid truth. Shift still forces the selection path (the grab
    /// never starts while Shift is held, per the CTX-0181 precedent).
    alt_drag: Option<AltDragState>,
    /// Active Mod+drag tiled-panel move (issue #1694, CTX-0966).
    ///
    /// Mod(Alt/Super)+Left-press on a tiled leaf grabs it; motion tracks
    /// the advisory preview target live, release re-parents with
    /// Hyprland-like placement. `None` when no drag is active; committed
    /// on release, cancelled when the cursor leaves the window.
    /// Presentation-only: never grid truth.
    tiled_drag: Option<TiledDragState>,
    /// Active border-drag split-divider resize (issue #1348).
    ///
    /// Plain left press on a split handle grabs the divider; motion
    /// adjusts the adjacent split ratio live (same clamped geometry as
    /// keyboard resize). `None` when no drag is active; cleared on release
    /// and when the cursor leaves the window. Never starts while Shift, Alt,
    /// or Super is held; a mouse-mode app no longer owns a divider press
    /// (issue #2828).
    border_drag: Option<BorderDragState>,
    /// Active Alt+edge float resize (CTX-1150, issue #1980 follow-up).
    ///
    /// Alt+Left-press on a structural float border grabs that edge; motion
    /// resizes the overlay bounds live (clamped, with grid/PTY follow via
    /// the layout install). `None` when no resize is active; cleared on
    /// release. Never starts while Shift is held and never while another
    /// drag is active.
    float_resize: Option<FloatResizeState>,
    /// A content-geometry gesture committed a layout that is not on screen
    /// yet (issue #2789).
    ///
    /// The gesture predicates clear as soon as the pointer is released, but
    /// the release can arrive before the event loop presents the last
    /// committed step. Until that commit paints, the present path keeps
    /// painting the committed bounds instead of interpolating a settle tween
    /// from the previously presented frame; a present that publishes the
    /// allocations clears it.
    content_geometry_commit_unpresented: bool,
    /// Pending dwell before hover activation moves focus (CTX-0334).
    ///
    /// `Some` only while `mouse.focus_follows_mouse` is enabled with a
    /// positive delay and the pointer has entered a non-focused pane; the
    /// entry time is compared against the deadline on each `tick_at` (the
    /// app schedules a wake at the deadline via `EventContext::set_wait_until`).
    /// A pointer that leaves the pane or a matching focus clears it, so a
    /// transient pass-through never steals focus. Presentation-only: never
    /// grid truth.
    hover_pending: Option<HoverPending>,
    /// Point at which the focused pane last gained focus (issue #2939).
    ///
    /// Physical cursor position in window space, recorded on every focus
    /// transition so directional focus can use the point the user actually
    /// entered the pane at when `mouse.focus_follows_mouse` is off (no live
    /// pointer intent). Containment is validated against the source frame at
    /// use time, so a stale entry never places the point outside its pane.
    /// Presentation-only: never grid truth.
    focus_point: Option<(ViewId, CursorPosition)>,
    /// Renderer-side panel animation tracker (RFC-0002, CTX-0341).
    ///
    /// Presentation-only chrome transitions (open/close/focus/workspace) with
    /// bounded durations and easings. Never grid truth; frame-on-demand is
    /// preserved because `is_active`/`next_deadline` gate the present path and
    /// a completed animation schedules no further wakeups. See
    /// [`crate::runtime::animations`].
    animator: PanelAnimator,
    /// Plugin-requested chrome-ring pulses (CTX-1139, DEC-0110).
    ///
    /// Presentation-only Core-owned fade hints drained from the bounded fx
    /// intent queue. Shares the single 8-surface budget with `animator`
    /// (enforced bidirectionally at both trigger sites). Never grid truth;
    /// frame-on-demand is preserved because `is_active`/`next_deadline`
    /// join the present-path gates and a completed pulse schedules no
    /// further wakeups. See [`crate::runtime::fx`].
    fx: FxPulseTracker,
    /// Frames retained for an in-flight close transition (RFC-0002).
    ///
    /// A removed `View` has no allocation to paint from, so its last presented
    /// frame is retained and painted as a fading ring/background until the
    /// close duration elapses. Bounded by [`MAX_CONCURRENT_ANIMATIONS`] and
    /// dropped as soon as its close animation completes.
    closing_frames: Vec<ClosingFrame>,
    /// Active workspace at the last present (RFC-0002 workspace transition
    /// detection). Mirrors `last_presented_focus` for the workspace kind.
    last_presented_workspace: usize,
    /// Last clipboard failure observed on the mouse-paste path (CTX-0158).
    ///
    /// Ghostty copies a committed left-drag selection to both the standard
    /// clipboard and the selection/primary clipboard; middle-click then
    /// pastes from the primary selection. Both selections live in
    /// `bitty-platform::Clipboard`, which is Wayland-first on Linux
    /// (`wayland-data-control` backend when `WAYLAND_DISPLAY` is set, X11
    /// fallback, fail-soft headless buffers otherwise — CTX-0160): there is
    /// no runtime-side primary buffer, so cross-app copy/paste works in both
    /// directions without a second source of truth.
    ///
    /// Reads/writes on the mouse path stay fail-soft (no paste, no panic,
    /// no block), but failures are recorded here instead of swallowed, so
    /// the embedder can surface them. A subsequent successful clipboard
    /// operation clears the slot. Bounded: at most one retained error.
    last_clipboard_error: Option<bitty_platform::PlatformError>,
    /// Host chrome action queued by a `mouse.right` / `mouse.middle` press
    /// (issue #2474), awaiting the embedder's chrome-action dispatch.
    ///
    /// Only a non-captured press queues here: the mouse-reporting branch
    /// returns first, so a pane that enabled mouse tracking always receives
    /// protocol bytes and never runs a host action. `None` is the inert
    /// default (right-click does nothing).
    pending_mouse_action: Option<bitty_config::ChromeAction>,
    last_cursor: Option<CursorPosition>,
    /// One-shot swallow for the left release paired with a plugin-band
    /// chrome-consumed press (CTX-0946 C1).
    ///
    /// A band press is consumed as Core chrome before capture, so the
    /// capturing app never saw the press and the paired release must not
    /// reach it as an orphan report. Set when [`band_host`](self::band_host) routing consumes a press, cleared
    /// (resolving the click into the drain queue) on the next left release.
    band_release_swallow: bool,
    /// Queued Core-routed band clicks awaiting application dispatch
    /// (CTX-0946 C1). Bounded by
    /// [`BAND_CLICK_QUEUE_MAX`](self::band_host::BAND_CLICK_QUEUE_MAX).
    band_click_queue: Vec<band_host::BandClickRequest>,
    /// Queued Core-routed band scrolls awaiting application dispatch
    /// (CTX-1190, issue #2008). Bounded by
    /// [`BAND_SCROLL_QUEUE_MAX`](self::band_host::BAND_SCROLL_QUEUE_MAX);
    /// consecutive ticks for one target coalesce into one slot.
    band_scroll_queue: Vec<band_host::BandScrollRequest>,
    /// Monotonic admission sequence across click/scroll/keyboard work
    /// (CTX-1332, C-D4). Checked-add; exhaustion refuses admission.
    admission_seq: u64,
    /// Origins captured from the live mount projection for the current band
    /// snapshot, before presentation (CTX-1332, C-D4). Never executable until
    /// a frame actually presents.
    pending_band_origins: Vec<band_host::BandOrigin>,
    /// Origins published by the last successfully presented frame
    /// (CTX-1332, C-D4). Input admission reads only this set.
    published_band_origins: Vec<band_host::BandOrigin>,
    /// Press-side band target armed by the last consumed band press
    /// (CTX-0946 C1 review: standard button semantics — the paired release
    /// routes only onto the same band run). `None` when no band press owns
    /// its release; cleared with the release swallow.
    band_press_target: Option<band_host::PressedBandTarget>,
    /// Button that armed the current band press (issue #2248). Only the
    /// matching release resolves the gesture.
    band_press_button: Option<band_host::BandButton>,
    /// Second button pressed on the same band row while the first gesture is
    /// armed (issue #2248). Its paired release is consumed so chrome keeps
    /// clipboard and capture authority even for multi-button gestures.
    band_extra_press: Option<band_host::BandButton>,
    /// Live hover state: the band item the pointer is on (issue #2411).
    /// Presentation-only; never part of capture or modal state.
    band_hover: Option<band_host::BandHoverState>,
    /// Window-cell anchor for the focusable overlay surface (issue #2411).
    plugin_overlay_anchor: Option<band_host::BandOverlayAnchor>,
    /// Bounded pending hover transitions for the cold phase (issue #2411).
    band_hover_queue: VecDeque<band_host::BandHoverRequest>,
    /// Headless host statistics for band routing and paint (CTX-0946).
    band_stats: band_host::BandHostStats,
    search_state: SearchState,
    pending_paste: Option<crate::paste::PendingPaste>,
    /// Consumes the repeat and release belonging to the Enter press that
    /// confirmed a pending paste (CTX-1505). The flag is cleared by that
    /// physical release so a later Enter is ordinary terminal input.
    pending_paste_enter_swallow: bool,
    /// Wall time when the current pending paste was gated (CTX-0192).
    ///
    /// Drives the transient banner: full summary for
    /// [`PASTE_BANNER_FULL_DURATION`], then a minimal flash while pending.
    /// `None` when no paste pends. Set with `Instant::now()` in
    /// `request_paste`; cleared on confirm/cancel.
    pending_paste_since: Option<std::time::Instant>,
    /// Whether the banner has collapsed to the flash phase (CTX-0192).
    ///
    /// Tracks the last painted phase so `tick` can force exactly one
    /// repaint on the full→flash transition, then idle with the flash
    /// retained on screen (never-silent while pending).
    paste_banner_collapsed: bool,
    /// Pending view/window close confirmation (CTX-0370).
    ///
    /// The gate arm for the `close_confirm` key: `view_close_request` /
    /// `window_close_request` arm it when the mode and PTY foreground-job
    /// state require confirmation; repeating the same close gesture confirms
    /// and `Esc` cancels (`cancel_pending_on_escape`). Presentation is the
    /// shared overlay pill in the present path, never grid truth. At most
    /// one arm exists at a time.
    pending_close_confirm: Option<PendingCloseConfirm>,
    osc_clipboard_read_allowed: bool,
    osc_clipboard_write_allowed: bool,
    /// Whether OSC 10/11 dynamic color sets are allowed (CTX-0381).
    ///
    /// Capability-gated like OSC 52 writes: default `false` means untrusted
    /// PTY output cannot repaint the default fg/bg; an embedder must grant
    /// it explicitly via [`Runtime::set_osc_color_set_allowed`]. Queries are
    /// unaffected (read-only, answered from the resolved palette).
    osc_color_set_allowed: bool,
    /// Dynamic foreground override from an authorized `OSC 10` set
    /// (CTX-0381); `None` = the resolved theme foreground.
    dynamic_foreground: Option<[u8; 3]>,
    /// Dynamic background override from an authorized `OSC 11` set
    /// (CTX-0381); `None` = the resolved theme background.
    dynamic_background: Option<[u8; 3]>,
    /// Dynamic cursor color override from an authorized `OSC 12` set
    /// (CTX-0820); `None` = the resolved theme cursor color.
    dynamic_cursor: Option<[u8; 3]>,
    /// When the active synchronized-update deferral window began (CTX-0380).
    ///
    /// `Some` while `DECSET 2026` is active; bounded by
    /// [`SYNC_UPDATE_DEFER_TIMEOUT`] so the window always eventually
    /// commits, and reset to `None` when the mode exits.
    sync_defer_since: Option<std::time::Instant>,
    /// When the current synchronized-update streaming burst first began
    /// (issue #3122), capping active input extensions at
    /// [`SYNC_UPDATE_MAX_DEFER_TIMEOUT`].
    sync_burst_since: Option<std::time::Instant>,
    /// Count of OSC 52 writes rejected for invalid base64 (CTX-0212).
    ///
    /// Fail-closed telemetry: the clipboard is left unchanged and a loud
    /// `eprintln!` warn fires per rejection, while this monotonic counter
    /// (wrapping) lets headless tests and the embedder observe the event
    /// without touching the real clipboard.
    osc52_rejected_writes: u64,
    /// Count of pastes clipped to `CLIPBOARD_MAX_BYTES` (R-004, CTX-0641).
    ///
    /// Truncated-paste telemetry: incremented exactly once per paste whose
    /// payload exceeded the 8192-byte post-acquisition bound, whether the
    /// clip happened in the platform bounded read (`paste_from_clipboard` /
    /// `paste_from_primary`) or at the inspection gate (`request_paste`
    /// for string seams). Monotonic (wrapping); the delivered paste is the
    /// bounded prefix either way, and confirm/cancel never change it.
    paste_truncated_pastes: u64,
    /// Input bytes dropped because the focused writer failed mid-write
    /// (CTX-0473). Wrapping telemetry: bytes that never reached the shell.
    input_write_dropped_bytes: u64,
    /// Reply bytes dropped because a PTY writer failed mid-write (CTX-0473).
    /// Covers the primary reply path and every per-pane reply path.
    reply_write_dropped_bytes: u64,
    /// Best-effort `flush` failures on reply/input writers (CTX-0473), where
    /// the bytes may or may not have reached the child.
    write_flush_failures: u64,
    /// Wakeup-forwarder thread spawns refused by the OS (CTX-0473).
    ///
    /// Fail-closed: the reader is handed back to the direct pump path and the
    /// runtime keeps running instead of panicking (`expect`) or going dark.
    forwarder_spawn_failures: u64,
    /// Rate-limited diagnostics for the OSC 52 reject hot path (CTX-0473).
    osc52_log: log_throttle::LogThrottle,
    /// Rate-limited diagnostics for the kitty-image reject hot path (CTX-0473).
    kitty_log: log_throttle::LogThrottle,
    /// Rate-limited diagnostics for shell/forwarder spawn failures (CTX-0473).
    spawn_log: log_throttle::LogThrottle,
    /// Consecutive empty renders of one text-bearing leaf and the leaf they
    /// belong to (bitty#3032). Reset the moment that leaf renders again.
    empty_leaf_retry: (Option<ViewId>, u8),
    /// One bounded from-truth rebuild is owed for [`Self::empty_leaf_retry`]
    /// (bitty#3032).
    ///
    /// Separate from `pending_full_redraw` because the guard runs while the
    /// frame is being built: the present that follows consumes the redraw
    /// flags at its start, so a flag set there would never survive to the next
    /// tick. This one is folded into the next tick's `pending_full` instead.
    empty_leaf_retry_owed: bool,
    /// Rate-limited diagnostic for the bounded empty-leaf retry (bitty#3032).
    empty_leaf_log: log_throttle::LogThrottle,
    /// Total failed real-GPU presents (issue #2570).
    ///
    /// Drives the bounded log policy: the first [`GPU_PRESENT_LOG_BURST`]
    /// failures log individually, then only every [`GPU_PRESENT_LOG_EVERY`]th
    /// one, so a permanently lost surface cannot flood stderr at 1 Hz forever.
    gpu_present_failures: u64,
    /// Bounded retry state after a failed GPU present (issue #2570).
    surface_retry: SurfaceRetry,
    /// Surface visibility gate (issue #2589, follow-up of #2570).
    ///
    /// `false` while the window is hidden: winit delivers `Suspended` when a
    /// Wayland shell surface unmaps (a Hyprland workspace switch-away), and
    /// `Resumed` when it re-maps. While hidden, the compositor may stop
    /// releasing swap-chain buffers, so every acquire would either park the
    /// main thread in the driver wait (the #2570 freeze suspect) or fail.
    /// The gate keeps every present off the occluded surface with damage
    /// retained; setting visibility back to `true` re-queues the presentation
    /// as a next-frame task on its own wake instead of presenting inline in
    /// the visibility transition. See `runtime::present`.
    surface_visible: bool,
    /// Next bounded self-heal attempt for a hidden surface that still retains
    /// work (bitty#2830 hypothesis 2).
    ///
    /// A lost reveal edge - a dropped `Resumed`/`Occluded(false)` delivery, a
    /// compositor that never re-sends the edge, a focus/workspace transition
    /// the embedder never saw - otherwise leaves the gate closed with damage
    /// retained and no armed wake at all, parking the loop in
    /// `ControlFlow::Wait` forever. While this is `Some`, the embedder joins
    /// it into its wake minimum and re-checks the surface; see
    /// [`Runtime::hidden_repair_deadline`]. `None` whenever the surface is
    /// visible or holds nothing to repaint, so an idle hidden window still
    /// arms nothing.
    hidden_repair_at: Option<std::time::Instant>,
    /// Deadline for the compositor to confirm the last committed frame
    /// (bitty#2989).
    ///
    /// A present can report success and still never reach the screen: the
    /// commit is dropped, or the compositor never samples the surface again.
    /// Damage is already consumed at that point, so there is no ordinary
    /// frame debt to wake a parked loop. A commit arms this bound; a served
    /// callback clears it. An expiry can spend one fast repaint slot, or
    /// escalate to the slow repair cadence once those slots are spent.
    /// Neither timer is armed on a healthy idle window.
    present_confirm_at: Option<std::time::Instant>,
    /// Consecutive unconfirmed presents since the last confirmation, bounded
    /// by the fast repaint limit.
    ///
    /// Reset by a compositor callback or an applied surface configuration,
    /// never by a driver commit alone.
    present_confirm_misses: u32,
    /// Once the fast budget is spent with the visibility gate open, only
    /// slow incarnation repairs are allowed up to the next confirmation.
    /// Holds the earliest time another Configure may be queued.
    present_incarnation_repair_after: Option<std::time::Instant>,
    /// Last observed count of successful Configure requests on this worker.
    presenter_configurations: u64,
    /// Whether [`Runtime::check_present_confirmation`] reopened a closed
    /// visibility gate speculatively (bitty#2989).
    ///
    /// The 300 ms starvation probe infers occlusion from an unanswered
    /// redraw, which is the same evidence a dropped frame leaves behind, so
    /// an expiry can be the counter-evidence that the surface is still
    /// mapped. That reopen is an *experiment*: nothing has yet proven the
    /// surface visible. While this is `true`, a repair attempt that fails or
    /// does not get a compositor confirmation closes the gate again and
    /// leaves a genuinely occluded surface its retained damage plus the
    /// bounded hidden repair - one blind attempt per occlusion epoch. A
    /// served confirmation or a real visibility edge resolves the speculation;
    /// a driver commit alone does not.
    speculative_present_reopen: bool,
    /// Test-only present-failure seam (issue #2570 B1).
    ///
    /// Forces the real-GPU branch and injects a bounded number of failures so
    /// the retry/recovery/damage behaviour is deterministic without an adapter.
    #[cfg(test)]
    test_present: Option<TestPresentSeam>,
    /// Test-only empty-leaf seam (bitty#3032): `(leaf, frames left)`.
    ///
    /// Clears that leaf's just-rendered primitives for the next `frames left`
    /// frames, which is the one condition production cannot reach on demand:
    /// a text-bearing leaf whose render comes back empty.
    #[cfg(test)]
    test_empty_leaf: Option<(ViewId, u32)>,
    pending_activation_gesture: Option<ActivationGesture>,
    /// Exact URI bound to [`Self::pending_activation_gesture`] at mint time
    /// (CTX-0577); consumed together with it so the live consumer never
    /// accepts a substitute target.
    pending_activation_uri: Option<String>,
    /// Safe OSC 8 URI under the intercepted modified left press (issue
    /// #1759, CTX-1006 review): a modified left release mints only when its
    /// safe URI matches this press URI, so a border-drag (or selection)
    /// press on a divider can never arm the link under the release. Cleared
    /// after every left release (the mint site takes it) and on any
    /// non-link left press.
    hyperlink_press_uri: Option<String>,
    /// Safe plaintext URI under the intercepted modified left press (issue
    /// #1760, mirroring #1759 pairing): a modified left release mints only
    /// when its safe URI matches this press URI. Cleared after every left
    /// release (the mint site takes it) and on any non-link left press.
    plaintext_press_uri: Option<String>,
    next_activation_gesture: u64,
    /// Plaintext URL span under the pointer with `Ctrl` held (issue #1760).
    ///
    /// Presentation-only hover state, distinct from #1759's OSC 8
    /// `hovered_hyperlink` (PR #1771) so the two paths coordinate without
    /// duplicating logic. Refreshed on cursor motion, cleared when the
    /// pointer leaves the window, the modifier is released, or the link
    /// goes stale; read by the cursor shape and the underline highlight.
    /// `None` when the pointer is not over a safe plaintext URL with the
    /// gesture modifier held.
    hovered_plaintext_url: Option<plaintext_url::HoveredPlaintextUrl>,
    /// OS hand-off for a runtime-authorized URL activation (CTX-0577).
    ///
    /// The click path never spawns a handler directly; it goes through this
    /// seam so tests can record the exact URL sequence. Defaults to
    /// [`SystemUrlOpener`] (the production native handler).
    url_opener: Box<dyn plugin::UrlOpener>,
    /// Count of hyperlink activations that passed the gate and were handed
    /// to the opener (CTX-0577 diagnostics).
    url_activations: u64,
    /// Count of hyperlink activations refused by the gate (no gesture, stale
    /// gesture, veto, or a URI outside the scheme allowlist).
    url_activation_refusals: u64,
    /// OSC 8 hyperlink span under the pointer (issue #1759, R-005).
    ///
    /// Presentation-only hover state: refreshed on cursor motion, cleared
    /// when the pointer leaves the window or the link goes stale, and read
    /// by the cursor shape, the underline highlight, and the sanitized URL
    /// preview. `None` when the pointer is not over a safe hyperlink.
    hovered_hyperlink: Option<layout_focus::HoveredHyperlink>,
    /// Suppresses hyperlink hover affordances while a focusable overlay
    /// capture holds (CTX-0943 + issues #1759/#1760).
    ///
    /// Set per tick by the app from `overlay_capture_active()`: while a modal
    /// owns input, underlying URL underlines, previews, and `Pointer` shapes
    /// stay hidden (the modal obscures the grid), and mint-adjacent hover
    /// re-resolves clear instead of re-arming. `false` in normal operation.
    hover_suppressed_by_overlay: bool,
    /// User-visible bell behavior (CTX-0577, `OQ-076` policy input).
    ///
    /// Defaults to [`bell::BellMode::Visual`]: `BEL` paints a bounded,
    /// self-expiring flash. Audible/off are embedder choices.
    bell_mode: bell::BellMode,
    /// Whether terminal-originated notifications (`OSC 9` / `OSC 777` /
    /// Kitty `OSC 99`) are allowed (CTX-0577, CTX-1008). Default `false`:
    /// no consent means no surface.
    osc_notification_allowed: bool,
    /// `RC-8` rate limiter shared by the bell and notification surfaces.
    bell_limiter: bell::Rc8Limiter,
    /// Bounded queue of admitted notifications awaiting presentation.
    notifications: bell::TerminalNotificationQueue,
    /// Bounded assembler for chunked Kitty `OSC 99` groups (CTX-1008).
    kitty_assembler: bell::KittyNotificationAssembler,
    /// Defensive second rate cap plus OS dispatch from the platform bridge
    /// crate (CTX-1008, CTX-1178, issue #1998).
    ///
    /// Core enforces RC-8 in [`Self::bell_limiter`] before anything reaches
    /// the OS; this bridge re-caps so a misbehaving caller can never flood
    /// the backend, then dispatches through the installed backend in the same
    /// call: one rate/dispatch path for the notification stream.
    /// Over-ceiling calls surface as rate drops, never queue without bound.
    /// The default backend is fail-closed (`NoopBackend`): admitted
    /// notifications still paint the in-grid banner while the OS miss is
    /// counted. Real runs install the per-platform backend via
    /// [`Self::install_platform_notification_backend`].
    notification_bridge: bitty_platform_services::NotificationBridge,
    /// Instant the visual bell flash was last admitted (bounded display).
    bell_flash_at: Option<std::time::Instant>,
    /// Current notification banner text and when it was first shown.
    notification_banner: Option<(String, std::time::Instant)>,
    /// Count of OSC notification requests dropped because consent is absent.
    notifications_denied: u64,
    /// Count of bell/notification events dropped by the `RC-8` limiter, plus
    /// OS hand-offs refused by the bridge defensive cap (CTX-1178).
    bell_rate_dropped: u64,
    /// OS hand-off for an admitted audible bell (CTX-0754, issue #1361).
    ///
    /// `None` (the default) is fail-closed: admitted audible requests are
    /// counted in [`Self::audible_bell_requests`] but make no sound. The
    /// app installs [`bitty_platform::OsBellSink`] at startup for real
    /// runs; tests install a recording double.
    bell_sink: Option<Box<dyn bitty_platform::BellSink>>,
    /// Admitted audible bell requests (`BellMode::Audible`/`Both`, past
    /// the `RC-8` limiter), whether or not a sink was installed.
    audible_bell_requests: u64,
    /// Admitted audible bell requests the sink reported as delivered.
    audible_bell_delivered: u64,
    /// Admitted audible bell requests not delivered (no sink installed,
    /// skipped, or failed).
    audible_bell_undelivered: u64,
    /// Admitted notifications the sink reported as delivered.
    notifications_os_delivered: u64,
    /// Admitted notifications not delivered (no sink installed, skipped,
    /// or failed).
    notifications_os_undelivered: u64,
    /// Plugin-originated notifications refused at admission since creation
    /// (CTX-1033, issue #1827): over the shared `RC-8` ceiling, queue-full,
    /// or empty after sanitizing. Queue-full refusals additionally appear in
    /// [`Self::notifications_queue_dropped`]; rate refusals additionally
    /// appear in [`Self::bell_rate_dropped`].
    plugin_notifications_dropped: u64,
    /// Observed `BEL` count for plugin telemetry (issue #1828).
    ///
    /// Incremented once per `BEL` on the cold-queue intake path, before the
    /// user-visible bell policy runs, so `Off` mode still observes the
    /// signal. Monotonic (saturating); the app diffs it per tick and emits
    /// at most one coalesced `terminal.bell` per tick.
    bell_observed: u64,
    // Input/Pointer RFC (CTX-0107) state for single-window slice
    enhanced_keyboard_flags: u32,
    /// xterm `modifyOtherKeys` level of the focused pane (`0` off, `1`
    /// "user", `2` all modifiers).
    ///
    /// Mirrors [`bitty_term_state::Modes::modify_other_keys`] through
    /// [`Self::sync_mode_caches_to_focus`] exactly like
    /// [`Self::enhanced_keyboard_flags`], so observers see the focused pane's
    /// negotiated protocol even across a focus transition with no PTY pump.
    modify_other_keys_level: u8,
    /// Button whose press a mouse-tracking app received (bitty#2938).
    ///
    /// Drag motion must carry the held button's identity (`ESC[<32;..M` for
    /// the left button) so apps can tell a drag from hover; `?1002` reports
    /// motion only while this is set. Cleared on the matching release and on
    /// capture loss (pointer leaves the window, window loses focus).
    mouse_drag_button: Option<MouseButton>,
    shift_pressed: bool,
    control_pressed: bool,
    alt_pressed: bool,
    /// Super/Hyper/Meta latches for the Kitty `CSI u` modifier bits 8/16/32
    /// (CTX-0755). Tracked from named key press/release like the other
    /// modifiers; the legacy xterm encoder ignores them (no legacy encoding
    /// exists), so the default-off differential proof is unaffected.
    super_pressed: bool,
    hyper_pressed: bool,
    meta_pressed: bool,
    // Focus/mouse capture tracking per lifecycle RFC
    focused: bool,
    mouse_capture_enabled: bool,
    // IME composition overlay (presentation only, not Terminal Truth)
    ime_preedit: Option<String>,
    ime_cursor: usize,
    /// Focused caret rect + preedit clip budget, refreshed each presented
    /// frame (CTX-0367). `None` when no focused cursor was painted.
    ime_caret: Option<ImeCaret>,
    /// CTX-0783: who owns raw key presses between IME keystrokes. Distinct
    /// from `ime_preedit`, which is presentation state: winit clears the
    /// preedit *before* emitting the commit, so the raw copy of the committing
    /// key arrives with no preedit left to suppress it.
    ime_key_claim: ImeKeyClaim,
    // Wheel accumulator for pixel scroll (candidate: 4*cell bound)
    wheel_accum_y: f32,
    wheel_accum_x: f32,
    // CTX-0185: fractional line-notch accumulator. `Lines` deltas are f32
    // (high-resolution wheels emit fractions of a notch); truncating each
    // event to `isize` dropped sub-notch motion entirely, which read as lag.
    // Scaled notches accumulate here and emit whole lines; clamped to one
    // frame's cap so a spinning wheel cannot bank unbounded drift.
    wheel_line_accum_y: f32,
    wheel_line_accum_x: f32,
    // DPI scale
    scale_factor: ScaleFactor,
    /// Text stack serving this runtime (CTX-1607: shaped default, crossfont
    /// fallback, headless for deterministic tests).
    text_stack: TextStack,
    /// Diagnostic recorded when the preferred text stack lost to a fallback
    /// (surfaced by [`Runtime::text_stack_note`], startup logs, and doctor).
    text_stack_note: Option<String>,
    /// Startup font size in points (CTX-0263 font zoom reset baseline).
    ///
    /// Per-window: cloned from the validated config at construction, never
    /// written back to the config file. `reset_zoom` restores this value.
    base_font_size: f32,
    /// Tail of previously seen PTY bytes retained so a terminal query split
    /// over two PTY reads is still recognized (CTX-0146). Bounded by
    /// [`crate::queries::QUERY_OVERLAP_MAX`]; raw query scans never retain
    /// more.
    query_overlap: Vec<u8>,
    /// Bounded ring of the last input events for screenshots-free debugging
    /// (CTX-0159, Issue #258). Published read-only to the `BITTY_SOCKET`
    /// introspection store; never affects terminal truth or PTY bytes.
    inspect_ring: crate::inspect::InputRing,
    /// Stored Kitty images plus cursor-anchored placements (CTX-0248).
    ///
    /// Presentation-only: composited topmost in the tick overlay path,
    /// never grid truth. Cleared per origin on alternate-screen entry
    /// (CTX-0254).
    kitty_images: bitty_rich::KittyImageLayer,
    /// Origin token of the PTY stream currently being drained (CTX-0254).
    ///
    /// `None` is the primary grid; `Some(view.0)` is the split-pane
    /// session swapped into the primary slots by `handle_pane_bytes`.
    /// Read by `kitty_display_image` to tag placements with their
    /// emitting pane, so the present layer confines each image to its
    /// own leaf (cross-pane spoof prevention). Always restored after
    /// the pane pump; never observed outside the drain path.
    kitty_origin: Option<u64>,
    /// Async local-medium worker queue (CTX-1110, follow-up of S3 #1918).
    ///
    /// The PTY poll never blocks on filesystem I/O: local-medium reads run
    /// on short-lived worker threads (one in flight, FIFO) while the poll
    /// keeps draining every pane. Bounded by split caps (8 global / 2 per
    /// origin live threads plus 64 global / 32 per origin queued requests);
    /// see `runtime::kitty_file`.
    kitty_local_queue: std::collections::VecDeque<kitty_file::KittyLocalRequest>,
    /// In-flight local-medium worker, if any (CTX-1110, single-flight).
    kitty_local_in_flight: Option<kitty_file::KittyLocalInFlight>,
    /// Timed-out orphan workers still blocked in the kernel (CTX-1110).
    /// Bounded by the global cap; reaped once finished, detached on drop.
    kitty_local_orphans: Vec<kitty_file::KittyLocalOrphan>,
    /// Delete-vs-enqueue generation per origin (CTX-1110 fix pass).
    ///
    /// Monotonic counter bumped on every rendered-layer delete/clear/
    /// retire for the origin; each queued local-medium request stamps the
    /// current value at enqueue and storing completions (display/virtual)
    /// drop silently when it moved (delete-wins, no resurrection).
    /// Memory: one `u64` per origin token ever seen (`None` primary plus
    /// pane `ViewId.0` values) — O(distinct origins), never per request
    /// or per wire id. Entries survive retire so a later leaf reusing a
    /// numeric id cannot accept a stale completion.
    kitty_local_delete_epoch: std::collections::HashMap<Option<u64>, u64>,
    /// Spanless `a=p` placements whose pixels have not landed yet
    /// (issue #2875).
    ///
    /// image.nvim's "normal" kitty backend transmits with `a=t,t=f` and
    /// then places with `a=p` and no `c=`/`r=`: the span comes from the
    /// image's own pixel size, which the async local-medium read has not
    /// stored yet when the placement command drains. The request is
    /// retained here (bounded, drop-oldest) and replayed by
    /// `Runtime::flush_pending_kitty_places` when the store lands, so a
    /// real client's inline image paints instead of being dropped.
    kitty_pending_places: std::collections::VecDeque<kitty_images::PendingKittyPlace>,
    /// Test-only worker deadline override in ms (`0` = production default).
    /// Unit tests only; see `runtime::kitty_file` for the contract.
    pub(crate) kitty_local_test_timeout_ms: u64,
    /// Test-only injected worker sleep in ms (`0` = none). Unit tests only.
    pub(crate) kitty_local_test_delay_ms: u64,
    /// Test-only injected worker panic. Unit tests only.
    pub(crate) kitty_local_test_panic: bool,
    /// Kitty decode/raster backend behind the Core-owned seam
    /// ([`bitty_rich::kitty_seam`]): the transmit and present paths call
    /// decode and raster through the
    /// [`bitty_rich::kitty_seam::KittyDecodeBackend`] and
    /// [`bitty_rich::kitty_seam::KittyRasterBackend`] traits, never the free
    /// functions directly. Construction installs the in-tree
    /// [`bitty_rich::kitty_seam::CoreKittyBackend`]; the composition root can
    /// swap it through [`Runtime::set_kitty_backend`], and the extension
    /// implements the same traits on its side, so swapping implementations
    /// never touches the call sites (W-147: no extension identifier in Core
    /// sources).
    kitty_graphics: bitty_rich::kitty_seam::KittyBackendHandle,
    /// Scaled-blit raster cache across present frames (S6, #1849), keyed
    /// by image identity plus content generation (never a bare id), frame
    /// index, and full/visible geometry.
    ///
    /// Pure optimization over the seam's clipped raster
    /// ([`bitty_rich::kitty_seam::KittyRasterBackend`]): a miss falls back
    /// to the uncached path, so correctness never depends on it. Bounded to
    /// 32 entries / 64 MiB (the per-frame ceilings);
    /// cleared wholesale on every layer mutation (store incl. eviction,
    /// protocol delete, `clear_origin`, `retire_origin`) so no stale entry
    /// can survive, with the generation in the key as defense-in-depth.
    /// Hits hand out owned clones so the S7 cursor punch stays safe.
    kitty_raster_cache: bitty_rich::KittyRasterCache,
    /// Image blits composited on the last presented frame (CTX-0252 F2).
    ///
    /// Latched on every successful present; idle ticks leave it unchanged.
    /// Bound by [`bitty_rich::KITTY_PRESENT_MAX_BLITS_PER_FRAME`].
    kitty_last_frame_images: usize,
    /// Alternate-screen origins latched at the last present (CTX-0248, #1550).
    ///
    /// A change across any visible pane origin forces a full present even when
    /// the grid generation is unchanged, so entering alt clears painted images
    /// (and leaving alt repaints the restored grid) instead of idling on a stale frame.
    kitty_alt_screens_latched: std::collections::BTreeSet<Option<u64>>,
    /// Origins whose alternate-screen image plane is currently live, plus
    /// the detached main-screen descriptors (#2442). Kept in lockstep with
    /// each origin's terminal-truth `alt_screen_active()` by
    /// [`Runtime::sync_kitty_screen`].
    kitty_alt_layers: std::collections::BTreeSet<Option<u64>>,
    /// Dormant main-screen descriptors per origin while its alt plane is
    /// live (see [`KittyAltStash`]).
    kitty_alt_stash: std::collections::BTreeMap<Option<u64>, KittyAltStash>,
    /// Last wall clock the Kitty animation tick ran at (S1, #1849).
    ///
    /// `None` until the first present: the first tick stamps without
    /// advancing (zero elapsed), and every later tick advances visible
    /// origins by the saturating elapsed since the stamp. Present-tick
    /// elapsed time is the only tick source — no dedicated timer — so
    /// virtual-clock tests (`tick_at`) pace animations deterministically.
    kitty_anim_last_tick: Option<std::time::Instant>,
    /// Decoded per-`View` background images (CTX-0347, RFC-0001/OQ-042).
    ///
    /// Loaded eagerly at construction from the validated config (global
    /// `decoration.background_image` plus every `views.*.background_image`),
    /// keyed by canonical path plus content identity. A load failure rejects
    /// the whole config; `--safe` leaves the store empty and never opens a
    /// file. The store owns the BG-4/BG-5 pool and the approved-root policy.
    backgrounds: bitty_rich::BackgroundStore,
    /// Configured path spelling -> resolved cache key (CTX-0347). The
    /// present path looks up by the same spelling the config carries, so no
    /// filesystem work happens per frame.
    background_keys: std::collections::HashMap<String, bitty_rich::BackgroundKey>,
    /// Scaled-background-blit cache across present frames (CTX-0347),
    /// keyed by source identity + fit + destination rect + DPI.
    background_rasters: bitty_rich::BackgroundRasterCache,
    /// The background state a live reload replaced (CTX-0898), kept until
    /// the reload commits so a rollback swaps it back instead of re-reading
    /// and re-decoding every image from disk. At most one generation is
    /// retained; [`Runtime::release_retained_backgrounds`] drops it.
    retained_backgrounds: Option<background_images::RetainedBackgrounds>,
    /// Per-pane `OSC 22` pointer-shape stacks (issue #1762).
    ///
    /// Presentation-only, never terminal truth: keyed by leaf [`ViewId`],
    /// empty (absent) means the default pointer. Cleared on `FullReset`
    /// (RIS) for the emitting pane and on pane exit; the app queries the
    /// focused leaf's icon each tick.
    pointer_stacks: pointer::PointerStacks,
}

/// Bounded read-only accounting for one layout leaf.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalDiagnostics {
    /// Stable layout view identifier.
    pub view_id: u64,
    /// Terminal identifier paired with the view. The current runtime keeps a
    /// one-to-one `t:N`/`v:N` mapping.
    pub terminal_id: u64,
    /// Whether the leaf currently owns a PTY-backed session.
    pub has_session: bool,
    /// Retained scrollback line count.
    pub scrollback_lines: usize,
    /// Capacity-accurate heap retained by terminal state.
    pub retained_heap_bytes: usize,
    /// Recorded direct child pid, when the PTY backend exposes one.
    pub child_pid: Option<u32>,
    /// Observed ownership lifecycle of the recorded child. Values are
    /// `unreaped`, `reaped`, or `absent`; `unreaped` does not assert that the
    /// child is currently running because this read-only query does not poll.
    pub child_state: &'static str,
}

/// Opaque, runtime-issued proof of a platform input gesture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivationGesture(u64);

/// Runtime-issued authorization for a non-local URL activation.
#[derive(Debug, PartialEq, Eq)]
pub struct UrlActivation {
    uri: String,
}

impl UrlActivation {
    /// The validated URI this authorization binds to.
    #[must_use]
    pub fn uri(&self) -> &str {
        &self.uri
    }
}

/// Runtime-issued authorization for a local-file URL activation.
#[derive(Debug, PartialEq, Eq)]
pub struct FileUrlActivation {
    uri: String,
}

impl FileUrlActivation {
    /// The validated local-file URI this authorization binds to.
    #[must_use]
    pub fn uri(&self) -> &str {
        &self.uri
    }
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("generation", &self.state.generation())
            .field("cold_queue_len", &self.cold_queue.len())
            .field("plugin_side_len", &self.plugin_host.side_queue().len())
            .field(
                "plugin_side_dropped",
                &self.plugin_host.side_queue().dropped(),
            )
            .field(
                "plugin_pipeline_dropped",
                &self.plugin_host.pipeline().total_dropped(),
            )
            .field("has_pty", &self.pty.is_some())
            .field(
                "has_pty_reader",
                &(self.pty_reader.is_some() || self.pty_forward_rx.is_some()),
            )
            .field("has_pty_writer", &self.pty_writer.is_some())
            .field("pane_sessions", &self.pane_sessions.len())
            .field("pending_input_len", &self.pending_input.len())
            .field("pending_input_dropped", &self.pending_input_dropped)
            .field("pending_full_redraw", &self.pending_full_redraw)
            .field("pending_paint_redraw", &self.pending_paint_redraw)
            .field("presents_coalesced", &self.presents_coalesced)
            .field("coalesced_pending", &self.coalesced_pending)
            .field("surface_visible", &self.surface_visible)
            .field("hidden_repair_at", &self.hidden_repair_at)
            .field("hidden_retained_work", &self.hidden_retained_work())
            .field("leaf_count", &self.layout.leaf_count())
            .field("focused", &self.focus.focused())
            .field("workspace_count", &self.workspaces.len())
            .field("active_workspace", &self.active_workspace)
            .field("session_pending", &self.session_pending.len())
            .field("session_primary_cwd", &self.session_primary_cwd.is_some())
            .field("session_restored", &self.session_restored)
            .field("has_session_backend", &self.session_backend.is_some())
            .field("panel_restore_policy", &self.panel_restore_policy.as_str())
            .field("panel_restore_inputs", &self.panel_restore_inputs.len())
            .field(
                "panel_restore_driver_source",
                &self.panel_restore_driver_source.is_some(),
            )
            .field("panel_restore_pending", &self.panel_restore_pending)
            .field("panel_restore_report", &self.panel_restore_report.len())
            .field("has_pending_ws_close", &self.pending_ws_close.is_some())
            .field("container", &self.container)
            .field("window_cells", &self.window_cells)
            .field(
                "plugin_drop_policy",
                &self.plugin_host.pipeline().drop_policy(),
            )
            .field("has_selection", &self.selection_state.is_some())
            .field(
                "selection_owner",
                &self.selection_state.as_ref().map(|sel| sel.owner),
            )
            .field(
                "selection_dragging",
                &self
                    .selection_state
                    .as_ref()
                    .is_some_and(|sel| sel.dragging),
            )
            .field("clipboard_headless", &self.clipboard.is_headless())
            .field("search_active", &self.search_state.is_active())
            .field("search_matches", &self.search_state.match_count())
            .field("search_current", &self.search_state.current_index())
            .field("search_mode", &self.search_mode)
            .finish_non_exhaustive()
    }
}

impl Drop for Runtime {
    /// Bounded teardown (CTX-0472): clears the waker so no post-destroy wake
    /// can observe torn-down state, drops forwarding receivers so blocked
    /// `send`s fail fast, drops owned `Pty`s so pumps reach EOF, then joins
    /// forwarder threads with [`FORWARDER_JOIN_TIMEOUT`].
    ///
    /// Never panics and never hangs beyond the join timeout plus one poll
    /// slice per thread. The timeout diagnostic is a best-effort stderr write,
    /// so it can wait on a wedged pipe; it never panics. A timed-out thread is
    /// detached (still owns its `PtyReader`, exits on EOF/disconnect); wakers
    /// must remain idempotent and Runtime-independent for that one
    /// post-detach wake.
    fn drop(&mut self) {
        self.shutdown_with_timeout(FORWARDER_JOIN_TIMEOUT);
    }
}

impl Runtime {
    /// Bounded teardown of PTY forwarder threads (CTX-0472).
    ///
    /// Clears the waker, drops forwarding receivers, drops owned `Pty`s
    /// (killing + reaping children so pumps reach EOF), then joins each
    /// forwarder with [`FORWARDER_JOIN_TIMEOUT`]. Returns `true` when every
    /// owned forwarder was joined, `false` when at least one timed out and
    /// was detached. Never panics. Joining is bounded by the timeout; the
    /// timeout diagnostic is a best-effort stderr write and can wait on a
    /// wedged pipe.
    pub fn shutdown(&mut self) -> bool {
        self.shutdown_with_timeout(FORWARDER_JOIN_TIMEOUT)
    }

    /// Teardown with an explicit join bound (CTX-0472).
    ///
    /// Same contract as [`shutdown`](Self::shutdown) with a caller-supplied
    /// `timeout` for tests and embedders with tighter/looser budgets.
    /// A zero timeout still drops the waker/receivers/`Pty`s promptly and
    /// joins only already-finished threads.
    ///
    /// The off-thread presenter is stopped first with its **own**
    /// `PRESENT_SHUTDOWN_BOUND` (250 ms), independent of `timeout`: a worker
    /// blocked in the compositor must never extend process teardown, and the
    /// bound is part of the presenter contract rather than the PTY join
    /// policy.
    pub fn shutdown_with_timeout(&mut self, timeout: std::time::Duration) -> bool {
        // bitty#2830: stop the off-thread presenter first, with its own
        // bounded wait. A worker blocked in the compositor's acquire is
        // detached rather than joined, so teardown never depends on a driver
        // call returning.
        self.shutdown_presenter();
        // bitty#1765 (slice 4): instance shutdown drops every secondary
        // window's swap chain, in registry order, exactly once. Without this a
        // sibling surface would only go away when the process exits, which is
        // not a teardown the embedder can observe or test.
        self.release_all_window_surfaces();
        // CTX-1361: stop every recorded component child before the PTY
        // teardown so no coprocess outlives the instance.
        if let Some(host) = self.component_host.as_mut() {
            let _ = host.shutdown();
        }
        self.component_host = None;
        // Clear first: no new promotes, no post-destroy wakes from retained
        // state. In-flight forwarders hold their own waker clone and may
        // fire once on EOF; that clone is Runtime-independent by contract.
        self.pty_waker = None;
        // Drop receivers so a forwarder blocked in `send` fails fast instead
        // of holding the pump backpressure chain open.
        self.pty_forward_rx = None;
        for sess in self.pane_sessions.values_mut() {
            sess.forward_rx = None;
        }
        // Take forwarder handles before dropping PTYs so timeout joins own
        // them. Handles are joined after the PTY drops below unblock pumps.
        let primary_handle = self.pty_forward_handle.take();
        let mut pane_handles = Vec::new();
        for sess in self.pane_sessions.values_mut() {
            if let Some(handle) = sess.forward_handle.take() {
                pane_handles.push(handle);
            }
        }
        // Drop owned PTYs to unblock pumps (EOF), which unblocks forwarders
        // parked in `recv`. Primary first, then panes (clearing drops every
        // pane `Pty`, killing + reaping pane children). Post-shutdown
        // `pane_count` reads 0, matching primary `has_pty() == false`.
        drop(self.pty.take());
        self.pane_sessions.clear();
        // CTX-1011 (#1775): every session is gone, so no buffered Kitty
        // `OSC 99` group has a live owner. Drop them rather than letting a
        // later spawn complete stale text.
        self.kitty_assembler.clear();
        let mut joined_all = true;
        if let Some(handle) = primary_handle {
            if !join_forwarder_with_timeout(handle, timeout) {
                joined_all = false;
            }
        }
        for handle in pane_handles {
            if !join_forwarder_with_timeout(handle, timeout) {
                joined_all = false;
            }
        }
        joined_all
    }
    /// Creates a runtime from `config`, validating the config eagerly and
    /// building the headless software surface and deterministic renderer.
    ///
    /// The initial layout is a single leaf `ViewId(1)` sized to `config`
    /// cols/rows with focus on that leaf and a container matching the grid.
    /// The owned [`PluginHost`] is created with the **accepted v1 default**
    /// [`DEFAULT_PLUGIN_DROP_POLICY`] (`DropOldest`, OQ-013 closed decision
    /// point per the accepted Plugin Platform RFC 2026-08-27, frontmatter
    /// `status: accepted`; bitty-docs open-questions register),
    /// pipeline capacity [`DEFAULT_PLUGIN_PIPELINE_CAPACITY`] (64) and side
    /// capacity [`DEFAULT_PLUGIN_SIDE_CAPACITY`] (128). `DropNewest` remains
    /// available via explicit opt-in through
    /// [`Self::with_plugin_drop_policy`] or [`Self::with_plugin_host`].
    ///
    /// # Errors
    ///
    /// [`RuntimeError::InvalidConfig`] for bad grid or font fields;
    /// [`RuntimeError::Render`] when the surface or renderer construction
    /// rejects the derived pixel extent or font query.
    pub fn new(config: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::with_plugin_drop_policy(config, DEFAULT_PLUGIN_DROP_POLICY)
    }

    /// Creates a runtime with an explicit [`DropPolicy`] for the plugin host.
    ///
    /// The caller chooses the queue-overflow policy explicitly. `DropOldest`
    /// is the accepted v1 default (OQ-013 closed decision point per the accepted Plugin Platform RFC
    /// 2026-08-27 and RFC § “Delivery, ordering, batching, and coalescing” point 3;
    /// frontmatter `status: accepted`; bitty-docs open-questions register).
    /// `DropNewest` is available via explicit opt-in; this constructor makes
    /// the choice visible at the call site.
    pub fn with_plugin_drop_policy(
        config: RuntimeConfig,
        drop_policy: DropPolicy,
    ) -> Result<Self, RuntimeError> {
        Self::with_plugin_host_capacity(
            config,
            drop_policy,
            DEFAULT_PLUGIN_PIPELINE_CAPACITY,
            DEFAULT_PLUGIN_SIDE_CAPACITY,
        )
    }

    /// Creates a runtime with explicit plugin-host capacities and drop policy.
    ///
    /// `pipeline_capacity` bounds each per-subscriber event queue; `side_capacity`
    /// bounds the [`HostObservation`] side queue per ADR-0003 rule 4
    /// (hot path never blocks, drops counted for `bitty plugin doctor`).
    pub fn with_plugin_host_capacity(
        config: RuntimeConfig,
        drop_policy: DropPolicy,
        pipeline_capacity: usize,
        side_capacity: usize,
    ) -> Result<Self, RuntimeError> {
        Self::with_plugin_host_capacity_and_rasterizer(
            config,
            drop_policy,
            pipeline_capacity,
            side_capacity,
            false,
            Clipboard::new,
        )
    }

    /// Test-only constructor: as [`Self::with_plugin_host_capacity`] but the
    /// glyph rasterizer is the deterministic [`HeadlessRasterizer`] instead of
    /// the shaped (or crossfont fallback) host font stack.
    ///
    /// The headless rasterizer derives every bitmap from the scalar and point
    /// size alone — no font file, no font metrics, no host state — and the
    /// software compositor uses integer arithmetic plus IEEE-exact `f32`
    /// math, so a tick's [`PresentStats`] and `headless_rgba` are
    /// byte-identical on every host. Golden tests use this seam to pin
    /// presented frames with hardcoded digests across Linux/macOS/Windows CI;
    /// production constructors keep `TextStackPreference::Auto` (shaped
    /// default, crossfont fallback), so this changes no production
    /// behavior. Hidden from rustdoc: not part of the product surface.
    ///
    /// # Errors
    ///
    /// Same as [`Self::with_plugin_host_capacity`].
    #[doc(hidden)]
    pub fn with_deterministic_rasterizer(config: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::with_plugin_host_capacity_and_rasterizer(
            config,
            DEFAULT_PLUGIN_DROP_POLICY,
            DEFAULT_PLUGIN_PIPELINE_CAPACITY,
            DEFAULT_PLUGIN_SIDE_CAPACITY,
            true,
            Clipboard::new,
        )
    }

    /// Builds only the finite input/VM regression's in-memory runtime.
    /// Default configuration has no image paths or roots; deterministic glyphs,
    /// software surface, and headless clipboard are selected before creation.
    /// Ordinary constructors retain their original backend selection.
    ///
    /// # Errors
    ///
    /// Returns the same validation/render errors as [`Self::new`].
    #[cfg(feature = "input-vm-test-support")]
    #[doc(hidden)]
    pub fn for_input_vm_regression() -> Result<Self, RuntimeError> {
        Self::with_plugin_host_capacity_and_rasterizer(
            RuntimeConfig::default(),
            DEFAULT_PLUGIN_DROP_POLICY,
            DEFAULT_PLUGIN_PIPELINE_CAPACITY,
            DEFAULT_PLUGIN_SIDE_CAPACITY,
            true,
            Clipboard::new_headless,
        )
    }

    fn with_plugin_host_capacity_and_rasterizer(
        config: RuntimeConfig,
        drop_policy: DropPolicy,
        pipeline_capacity: usize,
        side_capacity: usize,
        deterministic_rasterizer: bool,
        make_clipboard: fn() -> Clipboard,
    ) -> Result<Self, RuntimeError> {
        config.validate()?;
        if pipeline_capacity == 0 || side_capacity == 0 {
            return Err(RuntimeError::InvalidQueueCapacity);
        }
        // CTX-0223: the headless surface spans the window (grid pixels plus
        // the padding inset on every side); tick translates grid content by
        // the inset origin and the padding band keeps the clear color.
        let extent = config.window_extent();
        let surface = Surface::headless(extent).map_err(RuntimeError::from)?;
        let cell = CellMetrics::new(config.cell_width, config.cell_height)
            .expect("validated config guarantees non-zero cell metrics");
        let query = FontQuery {
            family: config.font_family.clone(),
            style: FontStyle::Normal,
            point_size: config.font_size,
        };
        // CTX-1607: the shaped `harfrust`/`swash` stack is the production
        // default; crossfont stays as the explicit fallback and headless
        // remains the deterministic CI/golden rasterizer. Every stack is
        // wrapped in the per-glyph fallback chain (CTX-0163 braille +
        // blocks; CTX-0368 symbols/emoji through the pinned platform tail,
        // with the RFC tofu box when no face covers the scalar). A font
        // stack that cannot load the configured family falls through to the
        // deterministic headless rasterizer with a diagnostic instead of
        // failing construction on a bare CI host.
        let selected = select_renderer(&config, &query, cell, deterministic_rasterizer)?;
        if let Some(note) = &selected.note {
            eprintln!("bitty: text stack fallback: {note}");
        }
        let renderer = selected.renderer;
        let text_stack = selected.stack;
        let text_stack_note = selected.note;
        let cols = config.cols;
        let rows = config.rows;
        let layout = default_layout(cols, rows);
        let focus = Focus::with_focus(ViewId::new(1));
        let container = default_container(cols, rows);
        let plugin_host = PluginHost::with_capacity(drop_policy, pipeline_capacity, side_capacity);
        let mut runtime = Self {
            cols,
            rows,
            config: config.clone(),
            parser: Parser::new(),
            state: State::with_scrollback_lines(config.scrollback),
            pty: None,
            pty_reader: None,
            pty_forward_rx: None,
            pty_forward_handle: None,
            pty_waker: None,
            primary_eof: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pty_writer: None,
            pane_sessions: BTreeMap::new(),
            pty_poll_turn: 0,
            primary_view: Some(ViewId::new(1)),
            primary_spawn: None,
            pending_input: Vec::new(),
            pending_input_dropped: 0,
            renderer,
            surface,
            gpu: None,
            window_surfaces: WindowSurfaces::new(),
            window_surface_drops: 0,
            presenter: None,
            pending_present: None,
            presenter_retry_at: None,
            offtick_present: None,
            abandoned_workers_alive: 0,
            abandoned_check_at: None,
            presenter_reattach_at: None,
            gpu_reattach_required: false,
            forced_repaint_requests: 0,
            forced_repaint_owed: false,
            forced_repaint_commits: 0,
            present_waker: None,
            inspect_publishes: std::sync::atomic::AtomicU64::new(0),
            cold_queue: ColdQueue::new(config.cold_queue_capacity),
            hang_gauges: Arc::new(HangGauges::new()),
            plugin_host,
            component_host: None,
            component_events: std::collections::VecDeque::new(),
            component_events_dropped: 0,
            last_presented_generation: u64::MAX,
            presented_leaf_frames: std::collections::BTreeMap::new(),
            scene_host: None,
            fullscreen_owner: None,
            tabs: self::tabs::TabHost::default(),
            last_workspace_panel_disposal: None,
            presented_scene_revision: 0,
            presented_scene_frames: std::collections::BTreeMap::new(),
            scene_frame: self::scene_present::SceneFrameReport::default(),
            scene_paint_refusals: 0,
            last_scene_paint_refusal: None,
            scene_a11y_refusals: 0,
            content_geometry_freezes: 0,
            content_restore_resizes: 0,
            content_input_swallowed: 0,
            content_input_dropped_bytes: 0,
            ui_panel_layers: std::collections::BTreeMap::new(),
            next_ui_panel_handle: 1,
            ui_panel_input: std::collections::BTreeMap::new(),
            ui_panel_events: std::collections::VecDeque::new(),
            ui_panel_events_dropped: 0,
            ui_panel_released: std::collections::BTreeMap::new(),
            stale_atlas_frame_rejects: 0,
            pending_full_redraw: true,
            pending_paint_redraw: false,
            min_present_interval: std::time::Duration::ZERO,
            last_present_at: None,
            presents_coalesced: 0,
            coalesced_pending: false,
            coalesced_deadline: None,
            present_settle: std::time::Duration::ZERO,
            settle_input_at: None,
            settle_burst_at: None,
            last_presented_allocations: Vec::new(),
            last_presented_focus: None,
            layout,
            focus,
            container,
            clipboard: make_clipboard(),
            selection_state: None,
            selection_autoscroll: None,
            click_tracker: ClickTracker::new(),
            last_click_count: crate::runtime::click::CLICK_COUNT_MIN,
            copy_mode: None,
            copy_mode_view: None,
            search_mode: false,
            search_view: None,
            search_result_generation: 0,
            scrollbar_drag: None,
            cursor_left_window: false,
            cursor_entry_pending: false,
            scrollbar_visible: false,
            alt_drag: None,
            tiled_drag: None,
            border_drag: None,
            float_resize: None,
            content_geometry_commit_unpresented: false,
            hover_pending: None,
            focus_point: None,
            animator: PanelAnimator::new(config.animations),
            fx: FxPulseTracker::new(),
            closing_frames: Vec::new(),
            last_presented_workspace: 0,
            last_clipboard_error: None,
            pending_mouse_action: None,
            paste_truncated_pastes: 0,
            last_cursor: None,
            band_release_swallow: false,
            band_click_queue: Vec::new(),
            band_scroll_queue: Vec::new(),
            admission_seq: 0,
            pending_band_origins: Vec::new(),
            published_band_origins: Vec::new(),
            band_press_target: None,
            band_press_button: None,
            band_extra_press: None,
            band_hover: None,
            plugin_overlay_anchor: None,
            band_hover_queue: VecDeque::new(),
            band_stats: band_host::BandHostStats::default(),
            search_state: SearchState::new(),
            pending_paste: None,
            pending_paste_enter_swallow: false,
            pending_paste_since: None,
            pending_close_confirm: None,
            paste_banner_collapsed: false,
            osc_clipboard_read_allowed: false,
            osc_clipboard_write_allowed: false,
            osc_color_set_allowed: false,
            dynamic_foreground: None,
            dynamic_background: None,
            dynamic_cursor: None,
            sync_defer_since: None,
            sync_burst_since: None,
            osc52_rejected_writes: 0,
            input_write_dropped_bytes: 0,
            reply_write_dropped_bytes: 0,
            write_flush_failures: 0,
            forwarder_spawn_failures: 0,
            osc52_log: log_throttle::LogThrottle::new(
                log_throttle::LOG_THROTTLE_WINDOW,
                log_throttle::LOG_THROTTLE_BURST,
            ),
            kitty_log: log_throttle::LogThrottle::new(
                log_throttle::LOG_THROTTLE_WINDOW,
                log_throttle::LOG_THROTTLE_BURST,
            ),
            spawn_log: log_throttle::LogThrottle::new(
                log_throttle::LOG_THROTTLE_WINDOW,
                log_throttle::LOG_THROTTLE_BURST,
            ),
            empty_leaf_retry: (None, 0),
            empty_leaf_retry_owed: false,
            empty_leaf_log: log_throttle::LogThrottle::new(log_throttle::LOG_THROTTLE_WINDOW, 1),
            gpu_present_failures: 0,
            surface_retry: SurfaceRetry::default(),
            // Issue #2589: the gate starts visible so the startup path and
            // every existing present schedule keep their pre-change behavior.
            surface_visible: true,
            hidden_repair_at: None,
            present_confirm_at: None,
            present_confirm_misses: 0,
            present_incarnation_repair_after: None,
            presenter_configurations: 0,
            speculative_present_reopen: false,
            #[cfg(test)]
            test_present: None,
            #[cfg(test)]
            test_empty_leaf: None,
            pending_activation_gesture: None,
            pending_activation_uri: None,
            hyperlink_press_uri: None,
            hovered_hyperlink: None,
            hovered_plaintext_url: None,
            plaintext_press_uri: None,
            hover_suppressed_by_overlay: false,
            next_activation_gesture: 1,
            url_opener: Box::new(plugin::SystemUrlOpener),
            url_activations: 0,
            url_activation_refusals: 0,
            bell_mode: config.bell_mode,
            osc_notification_allowed: false,
            bell_limiter: bell::Rc8Limiter::new(bell::RC8_WINDOW, bell::RC8_EVENTS_PER_WINDOW),
            notifications: bell::TerminalNotificationQueue::new(bell::NOTIFICATION_QUEUE_CAPACITY),
            kitty_assembler: bell::KittyNotificationAssembler::new(),
            notification_bridge: bitty_platform_services::NotificationBridge::new(Box::new(
                bitty_platform_services::NoopBackend,
            )),
            bell_flash_at: None,
            notification_banner: None,
            notifications_denied: 0,
            bell_rate_dropped: 0,
            bell_sink: None,
            audible_bell_requests: 0,
            audible_bell_delivered: 0,
            audible_bell_undelivered: 0,
            notifications_os_delivered: 0,
            notifications_os_undelivered: 0,
            plugin_notifications_dropped: 0,
            bell_observed: 0,
            enhanced_keyboard_flags: 0,
            modify_other_keys_level: 0,
            mouse_drag_button: None,
            shift_pressed: false,
            control_pressed: false,
            alt_pressed: false,
            super_pressed: false,
            hyper_pressed: false,
            meta_pressed: false,
            focused: true,
            mouse_capture_enabled: false,
            ime_preedit: None,
            ime_cursor: 0,
            ime_caret: None,
            ime_key_claim: ImeKeyClaim::Free,
            wheel_accum_y: 0.0,
            wheel_accum_x: 0.0,
            wheel_line_accum_y: 0.0,
            wheel_line_accum_x: 0.0,
            scale_factor: ScaleFactor::ONE,
            text_stack,
            text_stack_note,
            base_font_size: config.font_size,
            query_overlap: Vec::new(),
            inspect_ring: crate::inspect::InputRing::new(),
            kitty_images: bitty_rich::KittyImageLayer::new(),
            kitty_origin: None,
            kitty_graphics: std::sync::Arc::new(bitty_rich::kitty_seam::CoreKittyBackend::new()),
            kitty_local_queue: std::collections::VecDeque::new(),
            kitty_local_in_flight: None,
            kitty_local_orphans: Vec::new(),
            kitty_local_delete_epoch: std::collections::HashMap::new(),
            kitty_pending_places: std::collections::VecDeque::new(),
            kitty_local_test_timeout_ms: 0,
            kitty_local_test_delay_ms: 0,
            kitty_local_test_panic: false,
            kitty_raster_cache: bitty_rich::KittyRasterCache::new(),
            kitty_last_frame_images: 0,
            kitty_alt_screens_latched: std::collections::BTreeSet::new(),
            kitty_alt_layers: std::collections::BTreeSet::new(),
            kitty_alt_stash: std::collections::BTreeMap::new(),
            kitty_anim_last_tick: None,
            backgrounds: bitty_rich::BackgroundStore::deny_all(),
            background_keys: std::collections::HashMap::new(),
            background_rasters: bitty_rich::BackgroundRasterCache::new(),
            retained_backgrounds: None,
            workspaces: Vec::new(),
            next_workspace_id_raw: 1,
            active_workspace: 0,
            workspace_mru: std::collections::VecDeque::new(),
            scratchpads: Scratchpads::new(),
            pinned: PinnedStore::new(),
            pinned_offsets: std::collections::HashMap::new(),
            floats: FloatStore::new(),
            float_offsets: std::collections::HashMap::new(),
            anchored_sizes: std::collections::HashMap::new(),
            view_id_high_water: 0,
            session_pending: BTreeMap::new(),
            session_primary_cwd: None,
            session_restored: false,
            session_backend: None,
            panel_restore_policy: bitty_ui::PersistencePolicy::Ephemeral,
            panel_restore_inputs: Vec::new(),
            panel_restore_driver_source: None,
            panel_restore_pending: false,
            panel_restore_report: panel_restore::PanelRestoreReport::default(),
            pending_ws_close: None,
            window_cells: container,
            last_presented_bands: Vec::new(),
            panel_layout_mode: config.panel_layout_mode,
            panel_spiral: None,
            panel_spawn_rules: Vec::new(),
            overlay_modal_active: false,
            ipc_socket_path: None,
            cw_fold: bitty_rich::blocks::FoldState::new(),
            // Command targets join every live collection: fold/jump/copy
            // over shell commands is the core hint surface; panels join
            // via `cw_hint_register`. Headless-neutral (zero zones yields
            // zero command targets).
            cw_hints: crate::cw_present::CwHintEngine::new().with_commands(true),
            cw_hint_session: bitty_rich::hints::HintSession::new(),
            cw_hint_operator: None,
            cw_hint_label: String::new(),
            chrome_bands: ChromeBands {
                top: Vec::new(),
                bottom: Vec::new(),
                left: Vec::new(),
                right: Vec::new(),
            },
            plugin_overlay: None,
            presentation_overlay: None,
            presentation_overlay_paint: None,
            target_annotations: None,
            panel_target_ids: std::cell::RefCell::new(BTreeMap::new()),
            next_panel_target_raw: std::cell::Cell::new(0),
            pointer_stacks: pointer::PointerStacks::new(),
        };
        // CTX-0355: install the resolved palette on both the renderer (cell
        // defaults, ANSI, emitted fills) and the surface (clear color).
        runtime.renderer.set_theme_palette(config.theme);
        runtime.surface.set_theme_palette(config.theme);
        // CTX-0756 (issue #1359): seed the configured default cursor shape
        // (effective `terminal.cursor_style`) so new panes start on it and
        // app `DECSCUSR 0` resets resolve back to it.
        runtime.state.set_default_cursor_style(config.cursor_style);
        // CTX-1609: seed the East Asian Ambiguous width policy for every
        // later print on this terminal, and for the renderer's span math
        // (both paint paths re-measure cluster widths when placing glyphs).
        runtime.state.set_ambiguous_width(config.ambiguous_width);
        runtime.renderer.set_ambiguous_width(config.ambiguous_width);
        // CTX-1612: paint-time BiDi reordering is opt-in (`terminal.bidi`).
        runtime.renderer.set_bidi(config.bidi);
        runtime.init_workspaces();
        runtime.reload_backgrounds()?;
        Ok(runtime)
    }

    /// Creates a runtime that takes ownership of an already-constructed [`PluginHost`].
    ///
    /// Headless tests may pre-populate the host (grants, safe mode) before handing it to
    /// the runtime; this constructor preserves that state and does not re-create capacities.
    pub fn with_plugin_host(
        config: RuntimeConfig,
        plugin_host: PluginHost,
    ) -> Result<Self, RuntimeError> {
        config.validate()?;
        // CTX-0223: window-sized surface (see `with_plugin_host_capacity`).
        let extent = config.window_extent();
        let surface = Surface::headless(extent).map_err(RuntimeError::from)?;
        let cell = CellMetrics::new(config.cell_width, config.cell_height)
            .expect("validated config guarantees non-zero cell metrics");
        let query = FontQuery {
            family: config.font_family.clone(),
            style: FontStyle::Normal,
            point_size: config.font_size,
        };
        // CTX-1607: same text-stack selection as the capacity constructor
        // (shaped default, crossfont fallback, headless last resort).
        let selected = select_renderer(&config, &query, cell, false)?;
        if let Some(note) = &selected.note {
            eprintln!("bitty: text stack fallback: {note}");
        }
        let renderer = selected.renderer;
        let text_stack = selected.stack;
        let text_stack_note = selected.note;
        let cols = config.cols;
        let rows = config.rows;
        let layout = default_layout(cols, rows);
        let focus = Focus::with_focus(ViewId::new(1));
        let container = default_container(cols, rows);
        let mut runtime = Self {
            cols,
            rows,
            config: config.clone(),
            parser: Parser::new(),
            state: State::with_scrollback_lines(config.scrollback),
            pty: None,
            pty_reader: None,
            pty_forward_rx: None,
            pty_forward_handle: None,
            pty_waker: None,
            primary_eof: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pty_writer: None,
            pane_sessions: BTreeMap::new(),
            pty_poll_turn: 0,
            primary_view: Some(ViewId::new(1)),
            primary_spawn: None,
            pending_input: Vec::new(),
            pending_input_dropped: 0,
            renderer,
            surface,
            gpu: None,
            window_surfaces: WindowSurfaces::new(),
            window_surface_drops: 0,
            presenter: None,
            pending_present: None,
            presenter_retry_at: None,
            offtick_present: None,
            abandoned_workers_alive: 0,
            abandoned_check_at: None,
            presenter_reattach_at: None,
            gpu_reattach_required: false,
            forced_repaint_requests: 0,
            forced_repaint_owed: false,
            forced_repaint_commits: 0,
            present_waker: None,
            inspect_publishes: std::sync::atomic::AtomicU64::new(0),
            cold_queue: ColdQueue::new(config.cold_queue_capacity),
            hang_gauges: Arc::new(HangGauges::new()),
            plugin_host,
            component_host: None,
            component_events: std::collections::VecDeque::new(),
            component_events_dropped: 0,
            last_presented_generation: u64::MAX,
            presented_leaf_frames: std::collections::BTreeMap::new(),
            scene_host: None,
            fullscreen_owner: None,
            tabs: self::tabs::TabHost::default(),
            last_workspace_panel_disposal: None,
            presented_scene_revision: 0,
            presented_scene_frames: std::collections::BTreeMap::new(),
            scene_frame: self::scene_present::SceneFrameReport::default(),
            scene_paint_refusals: 0,
            last_scene_paint_refusal: None,
            scene_a11y_refusals: 0,
            content_geometry_freezes: 0,
            content_restore_resizes: 0,
            content_input_swallowed: 0,
            content_input_dropped_bytes: 0,
            ui_panel_layers: std::collections::BTreeMap::new(),
            next_ui_panel_handle: 1,
            ui_panel_input: std::collections::BTreeMap::new(),
            ui_panel_events: std::collections::VecDeque::new(),
            ui_panel_events_dropped: 0,
            ui_panel_released: std::collections::BTreeMap::new(),
            stale_atlas_frame_rejects: 0,
            pending_full_redraw: true,
            pending_paint_redraw: false,
            min_present_interval: std::time::Duration::ZERO,
            last_present_at: None,
            presents_coalesced: 0,
            coalesced_pending: false,
            coalesced_deadline: None,
            present_settle: std::time::Duration::ZERO,
            settle_input_at: None,
            settle_burst_at: None,
            last_presented_allocations: Vec::new(),
            last_presented_focus: None,
            layout,
            focus,
            container,
            clipboard: Clipboard::new(),
            selection_state: None,
            selection_autoscroll: None,
            click_tracker: ClickTracker::new(),
            last_click_count: crate::runtime::click::CLICK_COUNT_MIN,
            copy_mode: None,
            copy_mode_view: None,
            search_mode: false,
            search_view: None,
            search_result_generation: 0,
            scrollbar_drag: None,
            cursor_left_window: false,
            cursor_entry_pending: false,
            scrollbar_visible: false,
            alt_drag: None,
            tiled_drag: None,
            border_drag: None,
            float_resize: None,
            content_geometry_commit_unpresented: false,
            hover_pending: None,
            focus_point: None,
            animator: PanelAnimator::new(config.animations),
            fx: FxPulseTracker::new(),
            closing_frames: Vec::new(),
            last_presented_workspace: 0,
            last_clipboard_error: None,
            pending_mouse_action: None,
            paste_truncated_pastes: 0,
            last_cursor: None,
            band_release_swallow: false,
            band_click_queue: Vec::new(),
            band_scroll_queue: Vec::new(),
            admission_seq: 0,
            pending_band_origins: Vec::new(),
            published_band_origins: Vec::new(),
            band_press_target: None,
            band_press_button: None,
            band_extra_press: None,
            band_hover: None,
            plugin_overlay_anchor: None,
            band_hover_queue: VecDeque::new(),
            band_stats: band_host::BandHostStats::default(),
            search_state: SearchState::new(),
            pending_paste: None,
            pending_paste_enter_swallow: false,
            pending_paste_since: None,
            pending_close_confirm: None,
            paste_banner_collapsed: false,
            osc_clipboard_read_allowed: false,
            osc_clipboard_write_allowed: false,
            osc_color_set_allowed: false,
            dynamic_foreground: None,
            dynamic_background: None,
            dynamic_cursor: None,
            sync_defer_since: None,
            sync_burst_since: None,
            osc52_rejected_writes: 0,
            input_write_dropped_bytes: 0,
            reply_write_dropped_bytes: 0,
            write_flush_failures: 0,
            forwarder_spawn_failures: 0,
            osc52_log: log_throttle::LogThrottle::new(
                log_throttle::LOG_THROTTLE_WINDOW,
                log_throttle::LOG_THROTTLE_BURST,
            ),
            kitty_log: log_throttle::LogThrottle::new(
                log_throttle::LOG_THROTTLE_WINDOW,
                log_throttle::LOG_THROTTLE_BURST,
            ),
            spawn_log: log_throttle::LogThrottle::new(
                log_throttle::LOG_THROTTLE_WINDOW,
                log_throttle::LOG_THROTTLE_BURST,
            ),
            empty_leaf_retry: (None, 0),
            empty_leaf_retry_owed: false,
            empty_leaf_log: log_throttle::LogThrottle::new(log_throttle::LOG_THROTTLE_WINDOW, 1),
            gpu_present_failures: 0,
            surface_retry: SurfaceRetry::default(),
            // Issue #2589: the gate starts visible so the startup path and
            // every existing present schedule keep their pre-change behavior.
            surface_visible: true,
            hidden_repair_at: None,
            present_confirm_at: None,
            present_confirm_misses: 0,
            present_incarnation_repair_after: None,
            presenter_configurations: 0,
            speculative_present_reopen: false,
            #[cfg(test)]
            test_present: None,
            #[cfg(test)]
            test_empty_leaf: None,
            pending_activation_gesture: None,
            pending_activation_uri: None,
            hyperlink_press_uri: None,
            hovered_hyperlink: None,
            hovered_plaintext_url: None,
            plaintext_press_uri: None,
            hover_suppressed_by_overlay: false,
            next_activation_gesture: 1,
            url_opener: Box::new(plugin::SystemUrlOpener),
            url_activations: 0,
            url_activation_refusals: 0,
            bell_mode: config.bell_mode,
            osc_notification_allowed: false,
            bell_limiter: bell::Rc8Limiter::new(bell::RC8_WINDOW, bell::RC8_EVENTS_PER_WINDOW),
            notifications: bell::TerminalNotificationQueue::new(bell::NOTIFICATION_QUEUE_CAPACITY),
            kitty_assembler: bell::KittyNotificationAssembler::new(),
            notification_bridge: bitty_platform_services::NotificationBridge::new(Box::new(
                bitty_platform_services::NoopBackend,
            )),
            bell_flash_at: None,
            notification_banner: None,
            notifications_denied: 0,
            bell_rate_dropped: 0,
            bell_sink: None,
            audible_bell_requests: 0,
            audible_bell_delivered: 0,
            audible_bell_undelivered: 0,
            notifications_os_delivered: 0,
            notifications_os_undelivered: 0,
            plugin_notifications_dropped: 0,
            bell_observed: 0,
            enhanced_keyboard_flags: 0,
            modify_other_keys_level: 0,
            mouse_drag_button: None,
            shift_pressed: false,
            control_pressed: false,
            alt_pressed: false,
            super_pressed: false,
            hyper_pressed: false,
            meta_pressed: false,
            focused: true,
            mouse_capture_enabled: false,
            ime_preedit: None,
            ime_cursor: 0,
            ime_caret: None,
            ime_key_claim: ImeKeyClaim::Free,
            wheel_accum_y: 0.0,
            wheel_accum_x: 0.0,
            wheel_line_accum_y: 0.0,
            wheel_line_accum_x: 0.0,
            scale_factor: ScaleFactor::ONE,
            text_stack,
            text_stack_note,
            base_font_size: config.font_size,
            query_overlap: Vec::new(),
            inspect_ring: crate::inspect::InputRing::new(),
            kitty_images: bitty_rich::KittyImageLayer::new(),
            kitty_origin: None,
            kitty_graphics: std::sync::Arc::new(bitty_rich::kitty_seam::CoreKittyBackend::new()),
            kitty_local_queue: std::collections::VecDeque::new(),
            kitty_local_in_flight: None,
            kitty_local_orphans: Vec::new(),
            kitty_local_delete_epoch: std::collections::HashMap::new(),
            kitty_pending_places: std::collections::VecDeque::new(),
            kitty_local_test_timeout_ms: 0,
            kitty_local_test_delay_ms: 0,
            kitty_local_test_panic: false,
            kitty_raster_cache: bitty_rich::KittyRasterCache::new(),
            kitty_last_frame_images: 0,
            kitty_alt_screens_latched: std::collections::BTreeSet::new(),
            kitty_alt_layers: std::collections::BTreeSet::new(),
            kitty_alt_stash: std::collections::BTreeMap::new(),
            kitty_anim_last_tick: None,
            backgrounds: bitty_rich::BackgroundStore::deny_all(),
            background_keys: std::collections::HashMap::new(),
            background_rasters: bitty_rich::BackgroundRasterCache::new(),
            retained_backgrounds: None,
            workspaces: Vec::new(),
            next_workspace_id_raw: 1,
            active_workspace: 0,
            workspace_mru: std::collections::VecDeque::new(),
            scratchpads: Scratchpads::new(),
            pinned: PinnedStore::new(),
            pinned_offsets: std::collections::HashMap::new(),
            floats: FloatStore::new(),
            float_offsets: std::collections::HashMap::new(),
            anchored_sizes: std::collections::HashMap::new(),
            view_id_high_water: 0,
            session_pending: BTreeMap::new(),
            session_primary_cwd: None,
            session_restored: false,
            session_backend: None,
            panel_restore_policy: bitty_ui::PersistencePolicy::Ephemeral,
            panel_restore_inputs: Vec::new(),
            panel_restore_driver_source: None,
            panel_restore_pending: false,
            panel_restore_report: panel_restore::PanelRestoreReport::default(),
            pending_ws_close: None,
            window_cells: container,
            last_presented_bands: Vec::new(),
            panel_layout_mode: config.panel_layout_mode,
            panel_spiral: None,
            panel_spawn_rules: Vec::new(),
            overlay_modal_active: false,
            ipc_socket_path: None,
            cw_fold: bitty_rich::blocks::FoldState::new(),
            // Command targets join every live collection: fold/jump/copy
            // over shell commands is the core hint surface; panels join
            // via `cw_hint_register`. Headless-neutral (zero zones yields
            // zero command targets).
            cw_hints: crate::cw_present::CwHintEngine::new().with_commands(true),
            cw_hint_session: bitty_rich::hints::HintSession::new(),
            cw_hint_operator: None,
            cw_hint_label: String::new(),
            chrome_bands: ChromeBands {
                top: Vec::new(),
                bottom: Vec::new(),
                left: Vec::new(),
                right: Vec::new(),
            },
            plugin_overlay: None,
            presentation_overlay: None,
            presentation_overlay_paint: None,
            target_annotations: None,
            panel_target_ids: std::cell::RefCell::new(BTreeMap::new()),
            next_panel_target_raw: std::cell::Cell::new(0),
            pointer_stacks: pointer::PointerStacks::new(),
        };
        // CTX-0355: install the resolved palette on both the renderer (cell
        // defaults, ANSI, emitted fills) and the surface (clear color).
        runtime.renderer.set_theme_palette(config.theme);
        runtime.surface.set_theme_palette(config.theme);
        // CTX-0756 (issue #1359): seed the configured default cursor shape
        // (effective `terminal.cursor_style`) so new panes start on it and
        // app `DECSCUSR 0` resets resolve back to it.
        runtime.state.set_default_cursor_style(config.cursor_style);
        // CTX-1609: seed the East Asian Ambiguous width policy for every
        // later print on this terminal, and for the renderer's span math
        // (both paint paths re-measure cluster widths when placing glyphs).
        runtime.state.set_ambiguous_width(config.ambiguous_width);
        runtime.renderer.set_ambiguous_width(config.ambiguous_width);
        // CTX-1612: paint-time BiDi reordering is opt-in (`terminal.bidi`).
        runtime.renderer.set_bidi(config.bidi);
        runtime.init_workspaces();
        runtime.reload_backgrounds()?;
        Ok(runtime)
    }

    /// Convenience: default config runtime.
    ///
    /// # Errors
    ///
    /// Same as [`Runtime::new`]; default config is expected to succeed on
    /// every platform.
    pub fn with_defaults() -> Result<Self, RuntimeError> {
        Self::new(RuntimeConfig::default())
    }

    /// Attempts to attach a real GPU surface (vertical slice: one window/one terminal).
    ///
    /// The caller has created `gpu` via `GpuContext::initialize().await` and a
    /// `Surface` via `gpu.create_surface(&target)`. This method stores the
    /// GPU context so `tick` can present via `Surface::present_draw_list` with
    /// the real swapchain. When no GPU is available the headless seam remains.
    pub fn attach_gpu(&mut self, gpu: GpuContext, surface: Surface) {
        // Keep renderer as is (AnyRasterizer is the shaped default or its
        // crossfont fallback); surface and gpu are swapped wholesale.
        // Headless fallback remains if gpu later fails present (caller may
        // detach).
        // CTX-0355: the app constructs the real-GPU surface; install the
        // live palette (preserving any active OSC 4/10/11 overrides, matching
        // `attach_gpu_async` and `attach_window_surface`).
        surface.set_theme_palette(self.surface.theme_palette());
        self.shutdown_presenter();
        self.surface = surface;
        self.gpu = Some(gpu);
        self.pending_present = None;
        self.presenter_retry_at = None;
        self.gpu_reattach_required = false;
        self.presenter_reattach_at = None;
        self.pending_full_redraw = true;
    }

    /// Creates and configures a presentation surface for an already-admitted
    /// secondary window (bitty#1765, slice 2).
    ///
    /// The surface is created through the process's own [`GpuContext`] — one
    /// instance, one adapter, one device, several swap chains — and configured
    /// for `extent` at `opacity`, exactly like the primary's attach. The clear
    /// colour follows the live surface palette (OSC 4/10/11 overrides
    /// included), so a sibling window cannot paint a different background than
    /// the primary.
    ///
    /// Fail-closed: a refusal from the platform or the driver leaves the
    /// runtime's window set unchanged, so a window either paints or reports a
    /// typed reason — never a half-attached row.
    ///
    /// # Errors
    ///
    /// - [`WindowSurfaceError::NoOwnedGpu`] when the process owns no GPU
    ///   context: a headless run, or the off-thread Wayland presenter
    ///   (bitty#2830) that holds the only context on its worker thread.
    /// - Every [`bitty_render::windows::WindowSurfaces::attach`] failure
    ///   (duplicate, over capacity, zero extent, create, configure).
    pub fn attach_window_surface(
        &mut self,
        window: bitty_platform::WindowId,
        target: &bitty_platform::SurfaceTarget,
        extent: PhysicalSize,
        opacity: f32,
    ) -> Result<(), WindowSurfaceError> {
        let Some(gpu) = self.gpu.as_ref() else {
            return Err(WindowSurfaceError::NoOwnedGpu);
        };
        self.window_surfaces.attach(
            window,
            target,
            extent,
            opacity,
            self.surface.theme_palette(),
            gpu,
        )
    }

    /// Registers an already-created surface for a secondary window.
    ///
    /// The seam for a surface the embedder created itself, and what keeps the
    /// present fan-out testable without an adapter: a `Surface::headless` row
    /// composites in-process through the same entry points a swap chain uses.
    ///
    /// # Errors
    ///
    /// [`WindowSurfaceError::Duplicate`], [`WindowSurfaceError::OverCapacity`],
    /// or [`WindowSurfaceError::ZeroExtent`]; nothing is registered on
    /// refusal.
    pub fn adopt_window_surface(
        &mut self,
        window: bitty_platform::WindowId,
        surface: Surface,
        extent: PhysicalSize,
        opacity: f32,
    ) -> Result<(), WindowSurfaceError> {
        self.window_surfaces.adopt(window, surface, extent, opacity)
    }

    /// Reconfigures one secondary window's surface for a new extent.
    ///
    /// The caller passes the window's own physical inner size (re-read, never
    /// cached); a zero extent means the window is minimized/occluded and keeps
    /// the previous configuration.
    ///
    /// # Errors
    ///
    /// [`WindowSurfaceError::Unknown`] for a window with no surface,
    /// [`WindowSurfaceError::Configure`] when the swap chain refuses the
    /// extent, [`WindowSurfaceError::NoOwnedGpu`] for a real surface with no
    /// device.
    pub fn resize_window_surface(
        &mut self,
        window: bitty_platform::WindowId,
        extent: PhysicalSize,
    ) -> Result<(), WindowSurfaceError> {
        self.window_surfaces
            .resize(window, extent, self.gpu.as_ref())
    }

    /// Releases one secondary window's surface, returning whether a row was
    /// removed.
    ///
    /// Releasing the swap chain is what lets the OS window go away once its
    /// handle is dropped, so a close request routes here before the window's
    /// registry row is removed. Idempotent: a second release for the same
    /// window reports `false` and touches no ledger counter, so a retried close
    /// can never drop one surface twice.
    pub fn release_window_surface(&mut self, window: bitty_platform::WindowId) -> bool {
        self.window_surfaces.release(window).is_some()
    }

    /// Releases every secondary window's surface in attachment order
    /// (bitty#1765, slice 4), returning the identities in the order they were
    /// dropped.
    ///
    /// Called from [`Self::shutdown_with_timeout`], so instance teardown drops
    /// every sibling swap chain instead of leaving them to process exit. The
    /// order is the app's registry order (windows are admitted one after
    /// another), and each surface is dropped exactly once — the app's own
    /// per-window teardown can therefore run before or after this and the
    /// ledger still balances.
    pub fn release_all_window_surfaces(&mut self) -> Vec<bitty_platform::WindowId> {
        self.window_surfaces.release_all_ordered()
    }

    /// Hands the primary role to a surviving window's already-attached surface
    /// (bitty#1765, slice 4).
    ///
    /// Used when the primary window closes while other windows remain: the
    /// survivor's swap chain *moves* out of the secondary fleet into
    /// `Runtime::surface`, and the old primary surface — bound to the window
    /// being destroyed — is dropped by the same assignment. Moving, rather than
    /// creating a second surface for the same window, is what keeps the
    /// create/release ledger at exactly one drop per created surface.
    ///
    /// # Errors
    ///
    /// - [`WindowSurfaceError::PrimaryOwnedByPresenter`] when the off-thread
    ///   Wayland presenter holds the primary surface; handing it a different
    ///   window is not implemented, so the promotion is refused.
    /// - [`WindowSurfaceError::Unknown`] when the promoted window has no
    ///   attached surface (its attach was refused or deferred): promoting it
    ///   would leave the instance painting nothing.
    pub fn promote_window_surface(
        &mut self,
        window: bitty_platform::WindowId,
    ) -> Result<(), WindowSurfaceError> {
        if self.presenter.is_some() {
            return Err(WindowSurfaceError::PrimaryOwnedByPresenter);
        }
        let row = self
            .window_surfaces
            .take_for_primary(window)
            .ok_or(WindowSurfaceError::Unknown(window))?;
        let (surface, _extent, _opacity) = row.into_parts();
        // Keep the live palette (OSC 4/10/11 overrides included): the promoted
        // window must not paint a different background than the closed primary
        // did.
        surface.set_theme_palette(self.surface.theme_palette());
        // Drops the closed window's swap chain exactly once.
        self.surface = surface;
        self.pending_present = None;
        self.pending_full_redraw = true;
        Ok(())
    }

    /// Identities of the windows that currently have a presentation surface.
    #[must_use]
    pub fn window_surface_ids(&self) -> Vec<bitty_platform::WindowId> {
        self.window_surfaces.windows()
    }

    /// Lifetime create/release counters of the secondary surface fleet
    /// (bitty#1765, slice 4).
    ///
    /// The embedder reads this at teardown so a leaked swap chain is visible as
    /// `live() != 0` in the lifecycle log.
    #[must_use]
    pub fn window_surface_ledger(&self) -> bitty_render::windows::SurfaceLedger {
        self.window_surfaces.ledger()
    }

    /// Extent one secondary window's surface is configured for.
    #[must_use]
    pub fn window_surface_extent(&self, window: bitty_platform::WindowId) -> Option<PhysicalSize> {
        self.window_surfaces.get(window).map(|row| row.extent())
    }

    /// Whether any secondary window has a surface (one compare per present).
    #[must_use]
    pub fn has_window_surfaces(&self) -> bool {
        !self.window_surfaces.is_empty()
    }

    /// Cumulative count of secondary-window surfaces released because they
    /// refused a frame (bitty#1765, slice 2).
    ///
    /// The embedder compares this against its own last-seen value to report a
    /// dropped window once, instead of the runtime logging from inside the
    /// present path. Monotonic; wraps only in theory.
    #[must_use]
    pub fn window_surface_drops(&self) -> u64 {
        self.window_surface_drops
    }

    /// One-line `id:WxH` summary of the secondary surfaces, for lifecycle logs.
    #[must_use]
    pub fn window_surface_summary(&self) -> String {
        self.window_surfaces.summary()
    }

    /// Presents one already-built frame to every secondary window's surface
    /// (bitty#1765, slice 2).
    ///
    /// Split out of the tick present path so the fan-out is reachable from a
    /// test without building a full frame: the renderer route follows the
    /// primary's own policy (`gpu` present when a context is owned, headless
    /// composite otherwise). A sibling that refuses the frame is dropped and
    /// reported; it can never fail the primary's present.
    pub fn present_window_surfaces(
        &mut self,
        draw_list: &DrawList,
        atlas: Option<(&[u8], bitty_render::atlas::AtlasDims)>,
        color_atlas: Option<(&[u8], bitty_render::atlas::AtlasDims)>,
    ) -> WindowPresentReport {
        let report =
            self.window_surfaces
                .present_all(self.gpu.as_ref(), draw_list, atlas, color_atlas);
        self.window_surface_drops = self
            .window_surface_drops
            .saturating_add(report.dropped() as u64);
        report
    }

    /// Attaches the off-thread Wayland presenter (bitty#2830).
    ///
    /// The real [`Surface`] and [`GpuContext`] move to the dedicated
    /// `bitty-present` worker, which becomes the only code that calls
    /// `get_current_texture`/`present`. `self.surface` becomes a headless
    /// mirror at the same extent/opacity/theme so extent, opacity, memory, and
    /// present-plan queries keep their existing semantics without touching a
    /// surface the worker owns. `surface` must already be configured for
    /// `extent`/`opacity` (the embedder does that before attach).
    ///
    /// Only the Wayland path in the desktop embedder calls this. Every other
    /// platform, and every headless test, keeps [`Self::attach_gpu`] and the
    /// synchronous present path.
    ///
    /// # Errors
    ///
    /// Propagates a mirror-construction or presenter-spawn failure. Both the
    /// surface and the GPU context are consumed by this call, so an error
    /// leaves the runtime headless (the desktop embedder logs and continues
    /// headless rather than risking a half-transferred surface). The reattach
    /// requirement stays armed, so the embedder retries after the cooldown and
    /// does not stay headless until restart.
    pub fn attach_gpu_async(
        &mut self,
        gpu: GpuContext,
        surface: Surface,
        target: bitty_platform::SurfaceTarget,
        extent: PhysicalSize,
        opacity: f32,
    ) -> Result<(), RuntimeError> {
        // Carry the live palette (including OSC 4/10/11 dynamic overrides)
        // onto both the worker surface and the headless mirror; rebuilding the
        // mirror from `config.theme` would revert the window clear color.
        let palette = self.surface.theme_palette();
        surface.set_theme_palette(palette);
        let mirror = headless_mirror(extent, opacity, palette)?;
        // Build the replacement before dropping an inactive old presenter.
        // If creation fails, the exhausted presenter (and the reattach retry
        // state) survives instead of leaving the app permanently headless.
        // An active presenter should not reach this path (the embedder checks
        // `has_gpu` first); shut it down first if it does.
        if self
            .presenter
            .as_ref()
            .is_some_and(bitty_render::present::Presenter::is_active)
        {
            self.shutdown_presenter();
        }
        let presenter = match bitty_render::present::Presenter::spawn_gpu(
            gpu,
            surface,
            target,
            extent,
            opacity,
            bitty_render::present::PresenterConfig::default(),
            self.present_waker.clone(),
        ) {
            Ok(presenter) => presenter,
            Err(err) => {
                self.note_gpu_reattach_failure();
                return Err(RuntimeError::from(err));
            }
        };
        self.shutdown_presenter();
        self.surface = mirror;
        self.gpu = None;
        // bitty#1765 (slice 2): the primary surface (and the context with it)
        // just moved to the worker, so the runtime owns no device to present a
        // sibling surface with. Row release is fail-closed: a swap chain
        // presented to a device that did not create it fails validation.
        self.window_surfaces.release_all();
        self.presenter = Some(presenter);
        self.pending_present = None;
        self.presenter_retry_at = None;
        self.presenter_reattach_at = None;
        self.gpu_reattach_required = false;
        self.abandoned_workers_alive = 0;
        self.abandoned_check_at = None;
        self.pending_full_redraw = true;
        Ok(())
    }

    /// Registers the embedder's wake callback for presenter acknowledgements.
    ///
    /// The runtime keeps the callback for future attaches and forwards it to
    /// the live presenter immediately. Passing `None` clears it.
    pub fn set_present_waker(&mut self, waker: Option<bitty_render::present::PresentWake>) {
        self.present_waker = waker.clone();
        if let Some(presenter) = self.presenter.as_mut() {
            presenter.set_waker(waker);
        }
    }

    /// Detaches GPU, falling back to headless surface at current extent.
    pub fn detach_gpu(&mut self) {
        // Preserve the live palette (OSC overrides included), exactly like
        // resize/attach; `config.theme` is only the base table.
        let palette = self.surface.theme_palette();
        self.shutdown_presenter();
        if let Some(extent) = self.surface.extent() {
            if let Ok(s) = Surface::headless(extent) {
                s.set_theme_palette(palette);
                self.surface = s;
            }
        }
        self.gpu = None;
        // bitty#1765 (slice 2): the device that created every sibling surface
        // is being dropped here, so their swap chains are released rather than
        // left to fail validation on the next present.
        self.window_surfaces.release_all();
        self.pending_present = None;
        self.presenter_retry_at = None;
        self.presenter_reattach_at = None;
        self.gpu_reattach_required = false;
        self.abandoned_workers_alive = 0;
        self.abandoned_check_at = None;
        self.pending_full_redraw = true;
    }

    /// Presents a single theme-colored clear frame on the primary real-GPU
    /// surface (`CTX-1945`, `bitty#3337`).
    ///
    /// Returns `true` when an owned GPU context and non-headless surface are
    /// present and `Surface::present` succeeded. Fail-soft otherwise.
    #[must_use]
    pub fn present_initial_clear(&self) -> bool {
        self.gpu
            .as_ref()
            .is_some_and(|gpu| !self.surface.is_headless() && self.surface.present(gpu).is_ok())
    }

    /// Presents a single theme-colored clear frame on an attached secondary
    /// window surface (`CTX-1945`, `bitty#3337`).
    ///
    /// Returns `true` when an owned GPU context and the secondary surface
    /// exist and `Surface::present` succeeded. Fail-soft otherwise.
    #[must_use]
    pub fn present_window_clear(&self, window: bitty_platform::WindowId) -> bool {
        self.gpu
            .as_ref()
            .is_some_and(|gpu| self.window_surfaces.present_clear(window, gpu))
    }

    /// Whether a real GPU surface is attached and able to present.
    ///
    /// An inactive presenter (worker exited, recovery failed) reports
    /// `false`, which is what lets the embedder retry attachment instead of
    /// believing a dead surface is live.
    #[must_use]
    pub fn has_gpu(&self) -> bool {
        self.presenter
            .as_ref()
            .is_some_and(bitty_render::present::Presenter::is_active)
            || (self.gpu.is_some() && !self.surface.is_headless())
    }

    /// Whether the embedder should attempt a fresh GPU attach.
    ///
    /// True when a reattach is outstanding — the presenter's worker is dead and
    /// its built-in surface-creation budgets are spent, or a previous reattach
    /// attempt failed after consuming the last presenter — and the bounded
    /// reattach cooldown elapsed. The flag survives a failed
    /// [`Self::attach_gpu_async`], so the app keeps retrying instead of staying
    /// headless until restart. The call arms the cooldown so one failure
    /// cannot make the event loop recreate a GPU context every tick.
    pub fn needs_gpu_reattach(&mut self) -> bool {
        if !self.gpu_reattach_required {
            let Some(presenter) = self.presenter.as_ref() else {
                return false;
            };
            if presenter.is_active() || !presenter.is_exhausted() {
                return false;
            }
            self.gpu_reattach_required = true;
        }
        let now = std::time::Instant::now();
        if self.presenter_reattach_at.is_some_and(|at| now < at) {
            return false;
        }
        self.presenter_reattach_at = now.checked_add(self::present::PRESENT_REATTACH_RETRY);
        true
    }

    /// Records a failed full GPU reattach attempt.
    ///
    /// Keeps the requirement alive even when `attach_gpu_async` consumed the
    /// last presenter, so the embedder retries after the bounded cooldown
    /// instead of staying headless forever.
    fn note_gpu_reattach_failure(&mut self) {
        self.gpu_reattach_required = true;
        self.presenter_reattach_at =
            std::time::Instant::now().checked_add(self::present::PRESENT_REATTACH_RETRY);
    }

    /// Stops the off-thread presenter with its bounded shutdown.
    fn shutdown_presenter(&mut self) {
        if let Some(mut presenter) = self.presenter.take() {
            let bound = presenter.shutdown_bound();
            let _ = presenter.shutdown_bounded(bound);
        }
        if self.pending_present.take().is_some() {
            self.pending_full_redraw = true;
        }
        self.presenter_retry_at = None;
        self.abandoned_workers_alive = 0;
        self.abandoned_check_at = None;
        self.forced_repaint_owed = false;
        // bitty#2989: the confirmation belonged to the surface incarnation that
        // just went away, and so did its repair budget - a fresh incarnation
        // starts with the full one. The speculation survives on purpose
        // (review R8): the incarnation change does not prove the surface
        // visible, so dropping the flag while the gate is open would strand an
        // unresolved reopen. It is settled by the next commit/confirmation, and
        // a failed present of the new incarnation closes the gate.
        self.present_confirm_at = None;
        self.present_confirm_misses = 0;
        self.present_incarnation_repair_after = None;
        self.presenter_configurations = 0;
    }

    /// Current Kitty keyboard flags (7727 bitmask). 0 = legacy.
    #[must_use]
    pub fn enhanced_keyboard_flags(&self) -> u32 {
        self.enhanced_keyboard_flags
    }

    /// Current xterm `modifyOtherKeys` level of the focused pane.
    ///
    /// `0` means the option is off; `1`/`2` are the xterm "user" and "all
    /// modifiers" levels negotiated with `CSI > 4 ; Ps m`. Mirrors the
    /// focused pane's mode register (primary fallback for session-less
    /// leaves) like [`Self::enhanced_keyboard_flags`].
    #[must_use]
    pub fn modify_other_keys_level(&self) -> u8 {
        self.modify_other_keys_level
    }

    /// Whether Shift is currently latched (CTX-0159 read-only accessor).
    #[must_use]
    pub fn shift_pressed(&self) -> bool {
        self.shift_pressed
    }

    /// Whether Control is currently latched (CTX-0159 read-only accessor).
    #[must_use]
    pub fn control_pressed(&self) -> bool {
        self.control_pressed
    }

    /// Whether Alt is currently latched (CTX-0159 read-only accessor).
    #[must_use]
    pub fn alt_pressed(&self) -> bool {
        self.alt_pressed
    }

    /// Whether Super is currently latched (CTX-0755 read-only accessor).
    ///
    /// Feeds the Kitty `CSI u` super modifier bit (8); the legacy encoder
    /// ignores it.
    #[must_use]
    pub fn super_pressed(&self) -> bool {
        self.super_pressed
    }

    /// Whether Hyper is currently latched (CTX-0755 read-only accessor).
    ///
    /// Feeds the Kitty `CSI u` hyper modifier bit (16); the legacy encoder
    /// ignores it.
    #[must_use]
    pub fn hyper_pressed(&self) -> bool {
        self.hyper_pressed
    }

    /// Whether Meta is currently latched (CTX-0755 read-only accessor).
    ///
    /// Feeds the Kitty `CSI u` meta modifier bit (32); the legacy encoder
    /// ignores it.
    #[must_use]
    pub fn meta_pressed(&self) -> bool {
        self.meta_pressed
    }

    /// Whether the window currently holds keyboard focus (CTX-0159).
    #[must_use]
    pub fn is_window_focused(&self) -> bool {
        self.focused
    }

    /// Whether mouse-event capture is active (CTX-0159 read-only accessor).
    #[must_use]
    pub fn mouse_capture_active(&self) -> bool {
        self.mouse_capture_enabled
    }

    /// Snapshot of the bounded input ring, oldest first (CTX-0159).
    #[must_use]
    pub fn inspect_input_snapshot(&self, limit: usize) -> Vec<crate::inspect::InputEvent> {
        self.inspect_ring.snapshot(limit)
    }

    /// Number of retained input-ring events (CTX-0159).
    #[must_use]
    pub fn inspect_input_len(&self) -> usize {
        self.inspect_ring.len()
    }

    /// Events evicted at the bounded input-ring cap (CTX-0591).
    ///
    /// Counted attribution for the input-observability lane: the ring drops
    /// the oldest event when full, and this counter makes that loss visible
    /// to doctor surfaces instead of silent (devtools-rfc instrumentation
    /// "queue accounting"; P0-AC-014 parity with `cold_queue_dropped`).
    #[must_use]
    pub const fn inspect_input_dropped(&self) -> u64 {
        self.inspect_ring.dropped()
    }

    /// Number of inspect-snapshot publications (diagnostic/test seam).
    #[must_use]
    pub fn inspect_publish_count(&self) -> u64 {
        self.inspect_publishes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Modifier/latch snapshot for the inspect path.
    ///
    /// Owned and `Send`, with no borrow into the runtime: the devtools
    /// publisher and headless tests read the same values. The xterm
    /// `modifyOtherKeys` level rides along with the Kitty flags so an
    /// observer sees which key-encoding protocol the focused pane negotiated.
    #[must_use]
    pub fn inspect_modifier_snapshot(&self) -> crate::inspect::ModifierSnapshot {
        crate::inspect::ModifierSnapshot {
            shift: self.shift_pressed,
            control: self.control_pressed,
            alt: self.alt_pressed,
            enhanced_keyboard_flags: self.enhanced_keyboard_flags,
            modify_other_keys_level: self.modify_other_keys_level,
        }
    }

    /// Publish bounded read-only introspection snapshots to the `BITTY_SOCKET`
    /// live store (CTX-0159, Issue #258).
    ///
    /// Copies grid text, the input ring, modifier latches, and focus/window
    /// state into `bitty-ipc` globals (`&self` only; never mutates terminal
    /// truth, never writes to the PTY, never blocks). Called on input and on
    /// tick so socket probes observe typed text without screenshots.
    pub fn publish_inspect_snapshot(&self) {
        let _ = self
            .inspect_publishes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Issue #2875 scope 6 (a11y/scene contract): the devtools grid-text
        // snapshot is a text projection too, so a painted image that owns no
        // grid cell must show the object-replacement stand-in here rather
        // than an empty hole.
        let images = self.kitty_image_cell_spans_for_primary();
        let grid = crate::inspect::grid_text_from_snapshot_with_images(
            &self.state.snapshot(),
            crate::inspect::INSPECT_MAX_ROWS,
            crate::inspect::INSPECT_MAX_COLS,
            &images,
        );
        crate::inspect::publish_grid(&grid);
        crate::inspect::publish_input_ring(&self.inspect_ring.snapshot_all());
        crate::inspect::publish_modifiers(&self.inspect_modifier_snapshot());
        // CTX-0532: the focus/mode telemetry mirrors the reader attribution:
        // bracketed paste and focus reporting come from the focused pane's
        // own register (primary fallback for session-less leaves).
        let focus_modes = self.focused_modes();
        crate::inspect::publish_focus(&crate::inspect::FocusSnapshot {
            focused: self.focused,
            focused_view: self.focus.focused().map(|v| v.0),
            mouse_capture: self.mouse_capture_enabled,
            alt_screen: self.state.alt_screen_active(),
            bracketed_paste: focus_modes.bracketed_paste,
            focus_events: focus_modes.focus_events,
        });
    }

    /// Text stack actually serving this runtime (CTX-1607).
    ///
    /// [`TextStack::Shaped`] is the production default; `Crossfont` means
    /// the fallback was selected (see [`Self::text_stack_note`]) and
    /// `Headless` is the deterministic test rasterizer.
    #[must_use]
    pub const fn text_stack(&self) -> TextStack {
        self.text_stack
    }

    /// Diagnostic naming why the preferred text stack was not used.
    ///
    /// `None` when the preferred stack won (including an explicit
    /// `BITTY_TEXT_STACK=classic`); `Some` carries the fallback reason for
    /// startup logs and `bitty doctor`.
    #[must_use]
    pub fn text_stack_note(&self) -> Option<&str> {
        self.text_stack_note.as_deref()
    }

    /// True when the shaped stack serves this runtime.
    #[must_use]
    pub const fn is_shaped(&self) -> bool {
        self.text_stack.is_shaped()
    }

    /// Whether a real host font stack is active (shaped or crossfont).
    ///
    /// Compatibility accessor for the pre-CTX-1607 call sites that used this
    /// to distinguish a real font stack from the deterministic headless
    /// rasterizer; the stack itself is named by [`Self::text_stack`].
    #[must_use]
    pub const fn is_crossfont(&self) -> bool {
        self.text_stack.is_host()
    }

    /// Owned config view.
    #[must_use]
    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    /// Chrome bands for all edges (CTX-0890).
    ///
    /// Returns mounted plugin UI trees per edge for compositor rendering.
    #[must_use]
    pub fn chrome_bands(&self) -> &ChromeBands {
        &self.chrome_bands
    }

    /// Updates chrome bands from plugin runtime (CTX-0911, issue #1570).
    ///
    /// Accepts a plain `ChromeBands` struct following the LiveSnapshot pattern:
    /// TerminalApp reads `PluginRuntime::ui_blocks()`, converts to this plain
    /// struct, and pushes it into Runtime. bitty-runtime must not depend on
    /// plugin_runtime types directly.
    pub fn set_chrome_bands(&mut self, bands: ChromeBands) {
        if self.chrome_bands != bands {
            self.pending_full_redraw = true;
        }
        self.chrome_bands = bands;
        // CTX-1332 C-D4: without a live mount projection there is no
        // executable origin. Fail closed by clearing pending origins and
        // cancelling queued/armed admissions; the release swallow is kept.
        self.pending_band_origins.clear();
        self.retain_live_band_admissions(&[]);
        // Issue #2411: a replaced band tree ends any hover whose region it no
        // longer carries, so a tooltip cannot stay anchored to stale geometry.
        self.retain_live_band_hover();
    }

    /// Core-hosted overlay surface (CTX-0943, W-28 follow-up; issue #2411).
    ///
    /// The owner's `overlay`-slot block: the transient-capture owner while a
    /// focusable session holds, or — with no capture — the plugin that owns
    /// the live hovered band region, painted as a non-modal tooltip and
    /// anchored by [`Self::plugin_overlay_anchor`]. `None` otherwise. Follows
    /// the `ChromeBands` LiveSnapshot pattern: TerminalApp reads
    /// `PluginRuntime::ui_blocks()`, converts to the plain [`BandContent`]
    /// struct, and pushes it here.
    #[must_use]
    pub fn plugin_overlay(&self) -> Option<&BandContent> {
        self.plugin_overlay.as_ref()
    }

    /// Window-cell anchor for the overlay surface (issue #2411).
    ///
    /// `None` means the centered modal placement; `Some` names the live band
    /// item a hover-anchored tooltip is painted against.
    #[must_use]
    pub fn plugin_overlay_anchor(&self) -> Option<band_host::BandOverlayAnchor> {
        self.plugin_overlay_anchor
    }

    /// Anchors the focusable overlay surface to a band item, or clears the
    /// anchor (issue #2411).
    ///
    /// The application sets this from the live hover region of the surface's
    /// owner; `None` restores the centered modal placement. A cleared surface
    /// always clears the anchor, so a later overlay cannot inherit a stale
    /// tooltip position.
    pub fn set_plugin_overlay_anchor(&mut self, anchor: Option<band_host::BandOverlayAnchor>) {
        let anchor = anchor.filter(|_| self.plugin_overlay.is_some());
        if self.plugin_overlay_anchor != anchor {
            self.plugin_overlay_anchor = anchor;
            if self.plugin_overlay.is_some() {
                self.pending_full_redraw = true;
            }
        }
    }

    /// Updates the focusable-overlay surface (CTX-0943).
    ///
    /// Marks a full redraw only when the surface actually changes (appears,
    /// clears, or the retained block's version/content moves), so ticks stay
    /// idle while an unchanged overlay is up. `None` clears the surface and
    /// its hover anchor.
    pub fn set_plugin_overlay(&mut self, overlay: Option<BandContent>) {
        let changed = match (&self.plugin_overlay, &overlay) {
            (None, None) => false,
            (None, Some(_)) | (Some(_), None) => true,
            (Some(current), Some(next)) => {
                current.plugin_id != next.plugin_id
                    || current.slot != next.slot
                    || current.version != next.version
                    || current.root != next.root
            }
        };
        self.plugin_overlay = overlay;
        if self.plugin_overlay.is_none() {
            self.plugin_overlay_anchor = None;
        }
        if changed {
            self.pending_full_redraw = true;
        }
    }

    /// Presentation-only overlay surface (CTX-1431, `bitty` #2406).
    ///
    /// The live `overlay`-slot block of the one plugin holding the
    /// presentation session, or `None`. Paint-only: the surface has no
    /// hit-testing, no pointer capture, and no input routing, and it never
    /// touches the modal authority. Follows the focused view; a focus switch
    /// re-centers it and never dismisses it.
    #[must_use]
    pub fn presentation_overlay(&self) -> Option<&BandContent> {
        self.presentation_overlay.as_ref()
    }

    /// Updates the presentation-only overlay surface (CTX-1431).
    ///
    /// Marks a full redraw only when the surface actually changes (appears,
    /// clears, or the retained block's version/content moves), so ticks stay
    /// idle while an unchanged panel is up. `None` clears the surface.
    pub fn set_presentation_overlay(&mut self, overlay: Option<BandContent>) {
        let changed = match (&self.presentation_overlay, &overlay) {
            (None, None) => false,
            (None, Some(_)) | (Some(_), None) => true,
            (Some(current), Some(next)) => {
                current.plugin_id != next.plugin_id
                    || current.slot != next.slot
                    || current.version != next.version
                    || current.root != next.root
            }
        };
        self.presentation_overlay = overlay;
        if self.presentation_overlay.is_none() {
            self.presentation_overlay_paint = None;
        }
        if changed {
            self.pending_full_redraw = true;
        }
    }

    /// Paint accounting of the last presented presentation-only surface
    /// (issue #2849).
    ///
    /// Records the view the surface was drawn over, the rows and UTF-8 bytes
    /// admitted under the band-like budget, and whether the tail was dropped.
    /// `None` when the last frame painted no presentation surface, so a
    /// cleared session leaves no accounting residue.
    #[must_use]
    pub fn presentation_overlay_paint(&self) -> Option<PresentationPaint> {
        self.presentation_overlay_paint
    }

    /// Present-time target annotation batch (W-29 successor, issue #2253).
    ///
    /// The application pushes the active targeting session's bounded batch
    /// here once per cold tick. `None` clears it. Presentation-only: this
    /// never mutates grid, cursor, scrollback, or layout.
    pub fn set_target_annotations(
        &mut self,
        annotations: Option<std::rc::Rc<bitty_ui::HintAnnotationLayer>>,
    ) {
        let changed = match (&self.target_annotations, &annotations) {
            (None, None) => false,
            (Some(current), Some(next)) => {
                !std::rc::Rc::ptr_eq(current, next) && **current != **next
            }
            _ => true,
        };
        self.target_annotations = annotations;
        if changed {
            self.pending_full_redraw = true;
        }
    }

    /// Current target annotation batch, if any.
    #[must_use]
    pub fn target_annotations(&self) -> Option<&bitty_ui::HintAnnotationLayer> {
        self.target_annotations.as_deref()
    }

    /// Deterministic hit test for the annotated target regions.
    ///
    /// `pos` is the physical cursor position; the window-padding inset is
    /// removed and the point is converted to window cells before consulting
    /// the batch. `None` outside every annotated region, with no batch, or
    /// with degenerate cell metrics. Reads only: it never dispatches.
    #[must_use]
    pub fn target_annotation_at(&self, pos: CursorPosition) -> Option<bitty_ui::HintAnnotation> {
        let annotations = self.target_annotations.as_ref()?;
        let live = self.live_cell_metrics();
        if live.width == 0 || live.height == 0 {
            return None;
        }
        let (origin_x, origin_y) = self.window_grid_origin();
        let x = pos.x - f64::from(origin_x);
        let y = pos.y - f64::from(origin_y);
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let cell_w = f64::from(live.width);
        let cell_h = f64::from(live.height);
        let col = (x / cell_w).floor();
        let row = (y / cell_h).floor();
        if col < 0.0 || row < 0.0 || col > f64::from(u16::MAX) || row > f64::from(u16::MAX) {
            return None;
        }
        let point = bitty_ui::Point::new(col as u16, row as u16);
        if !annotations.viewport().contains_point(point) {
            return None;
        }
        annotations.hit_test(point).cloned()
    }

    /// Sets the panel-overlay modal bit (CTX-0482, issue #763).
    ///
    /// The panel integration drives this from
    /// [`bitty_ui::panel::OverlayManager::modal_active`] transitions: while
    /// a modal panel overlay is shown, the app's single capture predicate
    /// must swallow chrome chords instead of running them behind the modal.
    /// This bit is the *only* modal authority the panel overlay system may
    /// use; layout overlays (`LayoutNode::Overlay`) and `PresentationMode`
    /// never carry modal semantics.
    pub fn set_overlay_modal_active(&mut self, active: bool) {
        self.overlay_modal_active = active;
    }

    /// Whether a modal panel overlay currently captures dispatch (CTX-0482).
    ///
    /// `false` by default: no panel overlays are live in this slice, so the
    /// predicate behaves exactly as before until the panel path sets it.
    #[must_use]
    pub fn overlay_modal_active(&self) -> bool {
        self.overlay_modal_active
    }

    /// Snapshot of terminal truth for renderers or tests.
    #[must_use]
    pub fn snapshot(&self) -> bitty_term_state::Snapshot {
        self.state.snapshot()
    }

    /// Leaf that owns the runtime-global primary grid (CTX-0359).
    ///
    /// Rebound when the primary shell attaches
    /// ([`Runtime::spawn_shell_with_args`]) and when an explicit close
    /// removes the owner ([`Runtime::set_layout_closing`]). Temporary
    /// layouts that merely exclude the owner (zoom onto another leaf,
    /// workspace installs) leave it untouched, so zoom round-trips restore
    /// the same owner. The owner paints the primary snapshot and is the
    /// only session-less leaf whose input may fall back to the primary
    /// writer.
    #[must_use]
    pub fn primary_view(&self) -> Option<ViewId> {
        self.primary_view
    }

    /// Whether `view` owns the runtime-global primary grid (CTX-0359).
    #[must_use]
    pub fn is_primary_view(&self, view: &ViewId) -> bool {
        self.primary_view == Some(*view)
    }

    /// Whether leaf `view` actually paints the runtime-global primary grid.
    ///
    /// WS-INV-8: a leaf paints from at most one grid source — its own pane
    /// session when present, otherwise the primary grid iff it is the
    /// primary owner. `primary_view` alone is therefore not enough: a leaf
    /// that owns a pane session paints that session even while the owner id
    /// still names it, so the primary grid is hidden behind the pane grid.
    ///
    /// Issue #2389: close teardown must follow the same precedence as
    /// painting. Asking [`Self::is_primary_view`] alone tore down the
    /// hidden primary PTY and orphaned the pane session the closed panel was
    /// showing, because the re-home on a primary-owner close lands on the
    /// focused survivor even when that survivor owns a pane session.
    /// Read-only and O(1).
    #[must_use]
    pub fn paints_primary_grid(&self, view: &ViewId) -> bool {
        self.primary_view == Some(*view) && !self.pane_sessions.contains_key(view)
    }

    /// Current terminal state (read-only) for assertions.
    #[must_use]
    pub fn state(&self) -> &State {
        &self.state
    }

    /// Read-only bounded diagnostics for one terminal/view pair.
    ///
    /// The primary view uses the runtime-global terminal state; split views
    /// use their private session state. The returned values contain only
    /// identifiers, counts, byte accounting, and the recorded direct-child
    /// pid. No command, cwd, or host path is exposed.
    #[must_use]
    pub fn terminal_diagnostics(&self, view: ViewId) -> TerminalDiagnostics {
        let primary = self.primary_view == Some(view);
        if let Some(session) = self.pane_sessions.get(&view) {
            return TerminalDiagnostics {
                view_id: view.0,
                terminal_id: view.0,
                has_session: true,
                scrollback_lines: session.state.scrollback_len(),
                retained_heap_bytes: session.state.retained_heap_bytes(),
                child_pid: session.pty.pid(),
                child_state: if session.pty.is_reaped() {
                    "reaped"
                } else {
                    "unreaped"
                },
            };
        }

        let has_session = primary && self.pty.is_some();
        TerminalDiagnostics {
            view_id: view.0,
            terminal_id: view.0,
            has_session,
            scrollback_lines: if primary {
                self.state.scrollback_len()
            } else {
                0
            },
            retained_heap_bytes: if primary {
                self.state.retained_heap_bytes()
            } else {
                0
            },
            child_pid: if has_session { self.pty_pid() } else { None },
            child_state: if !has_session {
                "absent"
            } else if self.pty.as_ref().is_some_and(bitty_pty::Pty::is_reaped) {
                "reaped"
            } else {
                "unreaped"
            },
        }
    }

    /// Current `OSC 22` pointer shape for leaf `view`, if its stack is non-empty.
    ///
    /// Presentation-only (issue #1762): `None` means the default pointer.
    /// Headless test seam for the focused-window integration claim.
    #[must_use]
    pub fn pointer_shape_for(&self, view: ViewId) -> Option<bitty_vt::PointerShape> {
        self.pointer_stacks.current_for(view)
    }

    /// Current `OSC 22` pointer shape for the focused leaf, if any.
    ///
    /// `None` means the default pointer (empty stack, unknown focus, or no
    /// override). The app polls this each tick and applies it through
    /// `WindowHandle::set_cursor_icon` with a change gate.
    #[must_use]
    pub fn focused_pointer_shape(&self) -> Option<bitty_vt::PointerShape> {
        self.focused_view()
            .and_then(|view| self.pointer_stacks.current_for(view))
    }

    /// Platform cursor icon for the focused leaf (issue #1762).
    ///
    /// Fails open to [`bitty_platform::CursorIcon::Default`] when no shape is
    /// set: an empty stack, an unknown focus, or a pane exit all render the
    /// default pointer.
    #[must_use]
    pub fn cursor_icon_for_focused(&self) -> bitty_platform::CursorIcon {
        self.focused_pointer_shape()
            .map(pointer::cursor_icon_for_shape)
            .unwrap_or(bitty_platform::CursorIcon::Default)
    }

    /// Platform cursor icon for leaf `view` (per-view test seam).
    #[must_use]
    pub fn cursor_icon_for(&self, view: ViewId) -> bitty_platform::CursorIcon {
        self.pointer_shape_for(view)
            .map(pointer::cursor_icon_for_shape)
            .unwrap_or(bitty_platform::CursorIcon::Default)
    }

    /// Current surface extent, if the surface has been configured.
    #[must_use]
    pub fn surface_extent(&self) -> Option<PhysicalSize> {
        self.surface.extent()
    }

    /// Whether the runtime is presenting through the headless fake.
    ///
    /// False while an active off-thread presenter owns a real Wayland
    /// surface; an inactive/exhausted presenter reports headless so the
    /// embedder's reattach path can take over.
    #[must_use]
    pub fn is_headless(&self) -> bool {
        !self.has_gpu()
    }

    /// Number of queued cold-path events.
    #[must_use]
    pub fn cold_queue_len(&self) -> usize {
        self.cold_queue.len()
    }

    /// Capacity of the cold-path queue.
    #[must_use]
    pub fn cold_queue_capacity(&self) -> usize {
        self.cold_queue.capacity()
    }

    /// How many cold events have been dropped due to overflow.
    #[must_use]
    pub fn cold_queue_dropped(&self) -> u64 {
        self.cold_queue.dropped()
    }

    /// Lock-free gauges published for the process hang watchdog (bitty#2830).
    ///
    /// The composition root clones this handle into the watchdog monitor so a
    /// stalled main thread can be described without taking any runtime lock.
    #[must_use]
    pub fn hang_gauges(&self) -> &Arc<HangGauges> {
        &self.hang_gauges
    }

    /// Republishes the lock-free hang gauges after an embedder-level flush.
    ///
    /// [`Self::tick_at`] publishes before and after the tick, but the desktop
    /// embedder flushes PTY replies *after* the tick returns (the post-present
    /// `ReplyFlush` phase). Without this second publication `pending_replies`
    /// keeps the pre-flush count until the next tick, so an otherwise idle
    /// park can be reported as `pending=replies` after the queues were
    /// already drained (bitty#2830). The stores are relaxed and cheap; this
    /// runs once per presented frame.
    pub fn refresh_hang_gauges(&self) {
        self.publish_hang_gauges();
    }

    /// Publishes the per-tick queue, layout, and content gauges.
    ///
    /// Called at the end of [`Self::tick_at`] on every return path. `Relaxed`
    /// stores only; the values are diagnostics and never gate behavior.
    fn publish_hang_gauges(&self) {
        self.hang_gauges
            .set_cold_queue(self.cold_queue.len(), self.cold_queue.dropped());
        self.hang_gauges.set_plugin_pipeline(
            self.plugin_host.pipeline().total_queued_events(),
            self.plugin_host.pipeline().total_queued_bytes(),
        );
        self.hang_gauges.set_plugin_side(
            self.plugin_host.side_queue().len(),
            self.plugin_host.side_queue().dropped(),
        );
        self.hang_gauges
            .set_component_events(self.component_events.len(), self.component_events_dropped);
        let content_bytes = self.retained_content_bytes();
        self.hang_gauges.set_layout(
            self.pane_sessions.len(),
            self.layout.leaf_count(),
            content_bytes,
        );
        let bands = self.chrome_bands.top.len()
            + self.chrome_bands.bottom.len()
            + self.chrome_bands.left.len()
            + self.chrome_bands.right.len();
        let panels = self
            .scene_host
            .as_ref()
            .and_then(|host| host.try_borrow().ok().map(|host| host.panel_count()))
            .unwrap_or(0);
        self.hang_gauges.set_panel_bindings(panels, bands);
        // bitty#2830 hypothesis 2: the occlusion/reveal stall shape. The
        // watchdog names it as `pending=hidden-damage` and uses it to arm the
        // no-present detector, so it must be published even when nothing else
        // about a hidden frame changes.
        self.hang_gauges
            .set_hidden_damage(self.hidden_retained_work());
        self.hang_gauges
            .set_pending_replies(self.pending_reply_bytes());
    }

    /// Bytes accepted by the bounded PTY writer FIFOs and not yet written.
    ///
    /// bitty#2830: this is the production writer backlog the watchdog names as
    /// `pending=pty`. The headless observation buffer (`pending_input`) is a
    /// separate, test-only seam and is not production backlog, so it is
    /// deliberately not published here.
    fn pending_writer_bytes(&self) -> usize {
        let mut bytes = self.pty_writer.as_ref().map_or(0, PtyWriter::queued_bytes);
        for session in self.pane_sessions.values() {
            bytes = bytes.saturating_add(session.writer.queued_bytes());
        }
        bytes
    }

    /// Bytes of PTY replies queued across every live grid and not yet answered.
    ///
    /// bitty#2830: replies are bounded (`REPLY_CAP_BYTES` per grid) and drained
    /// on every poll, so a non-zero value at an idle park names a child query
    /// whose answer is still held. The watchdog reports it as `pending=replies`.
    fn pending_reply_bytes(&self) -> usize {
        let mut bytes = self.state.pending_reply_bytes();
        for session in self.pane_sessions.values() {
            bytes = bytes.saturating_add(session.state.pending_reply_bytes());
        }
        bytes
    }

    /// Estimated retained terminal content bytes across every live grid.
    ///
    /// Counts the visible grid plus retained scrollback rows at their cell
    /// width. This is an accounting estimate (the cell struct plus inline
    /// style), not an allocator measurement; it exists to make long-run growth
    /// visible in a hang dump, and it is bounded by the configured scrollback
    /// caps by construction.
    fn retained_content_bytes(&self) -> u64 {
        fn grid_bytes(state: &State, cols: usize) -> u64 {
            let cell = std::mem::size_of::<Cell>();
            let rows = state.scrollback_len().saturating_add(state.height());
            u64::try_from(rows)
                .unwrap_or(u64::MAX)
                .saturating_mul(u64::try_from(cols).unwrap_or(u64::MAX))
                .saturating_mul(u64::try_from(cell).unwrap_or(u64::MAX))
        }
        let mut bytes = grid_bytes(&self.state, self.cols);
        for session in self.pane_sessions.values() {
            let cols = session.state.width();
            bytes = bytes.saturating_add(grid_bytes(&session.state, cols));
        }
        bytes
    }

    /// Drains all queued cold-path events in FIFO order.
    pub fn drain_cold_events(&mut self) -> Vec<ColdEvent> {
        self.cold_queue.drain()
    }

    // ------------------------------------------------------------------
    // Bell / notification policy (CTX-0577, M1-16 / issue #1142)
    // ------------------------------------------------------------------

    /// Sets the user-visible bell behavior (CTX-0577, `OQ-076` policy input).
    ///
    /// Defaults to [`bell::BellMode::Visual`]. `Audible`/`Both` hand one
    /// ring per admitted `BEL` to the installed
    /// [`bitty_platform::BellSink`] (CTX-0754): with no sink installed the
    /// request is counted in [`Self::audible_bell_requests`] and stays
    /// silent (fail-closed), so tests and headless runs never beep.
    pub fn set_bell_mode(&mut self, mode: bell::BellMode) {
        self.bell_mode = mode;
    }

    /// Current user-visible bell behavior.
    #[must_use]
    pub const fn bell_mode(&self) -> bell::BellMode {
        self.bell_mode
    }

    /// Allows or denies terminal-originated notifications (`OSC 9` /
    /// `OSC 777` / Kitty `OSC 99`, CTX-0577/CTX-1008; CTX-1011 revocation).
    ///
    /// Default-deny: untrusted PTY output can never surface a desktop
    /// notification unless an embedder grants this explicitly. Denied
    /// requests are counted in [`Self::notifications_denied`], never queued.
    /// Revoking consent (setting `false`) additionally discards every
    /// buffered Kitty `OSC 99` partial (counted in
    /// [`Self::kitty_partials_discarded`]): already-buffered groups are
    /// invalidated, so re-enabling starts empty and a later chunk can never
    /// complete pre-revocation text.
    pub fn set_osc_notification_allowed(&mut self, allowed: bool) {
        if self.osc_notification_allowed && !allowed {
            self.kitty_assembler.clear();
        }
        self.osc_notification_allowed = allowed;
    }

    /// Whether terminal-originated notifications are currently allowed.
    #[must_use]
    pub const fn osc_notification_allowed(&self) -> bool {
        self.osc_notification_allowed
    }

    /// Count of notification requests denied because consent is absent.
    #[must_use]
    pub const fn notifications_denied(&self) -> u64 {
        self.notifications_denied
    }

    /// Count of bell/notification events dropped by the `RC-8` limiter, plus
    /// OS hand-offs refused by the bridge defensive cap (CTX-1178).
    #[must_use]
    pub const fn bell_rate_dropped(&self) -> u64 {
        self.bell_rate_dropped
    }

    /// Over-ceiling events refused by the bridge defensive cap (CTX-1008,
    /// CTX-1178).
    ///
    /// Core enforces RC-8 before the bridge runs, so this counter stays zero
    /// in normal operation; it advances only when the defensive window
    /// disagrees with RC-8 (mixed terminal-plus-plugin bursts inside one
    /// second). Each refusal is also counted in [`Self::bell_rate_dropped`]
    /// and [`Self::notifications_os_undelivered`].
    #[must_use]
    pub const fn notifications_bridge_dropped(&self) -> u64 {
        self.notification_bridge.rate_dropped()
    }

    /// Kitty `OSC 99` groups currently buffered awaiting completion.
    #[must_use]
    pub fn kitty_partials_pending(&self) -> usize {
        self.kitty_assembler.len()
    }

    /// Kitty `OSC 99` groups evicted to the partial bound.
    #[must_use]
    pub const fn kitty_partials_evicted(&self) -> u64 {
        self.kitty_assembler.evicted()
    }

    /// Kitty `OSC 99` groups discarded to session close/replacement or
    /// consent revocation (CTX-1011, issue #1775).
    #[must_use]
    pub const fn kitty_partials_discarded(&self) -> u64 {
        self.kitty_assembler.discarded()
    }

    /// Notifications dropped to queue overflow.
    #[must_use]
    pub const fn notifications_queue_dropped(&self) -> u64 {
        self.notifications.dropped()
    }

    /// Plugin-originated notifications refused at admission since creation
    /// (CTX-1033, issue #1827).
    #[must_use]
    pub const fn plugin_notifications_dropped(&self) -> u64 {
        self.plugin_notifications_dropped
    }

    /// Number of admitted notifications awaiting presentation.
    #[must_use]
    pub fn pending_notification_count(&self) -> usize {
        self.notifications.len()
    }

    /// Whether the visual bell flash is currently active at `now`.
    #[must_use]
    pub fn visual_bell_active_at(&self, now: std::time::Instant) -> bool {
        self.bell_mode.visual()
            && self.bell_flash_at.is_some_and(|since| {
                now.saturating_duration_since(since) < bell::BELL_FLASH_DURATION
            })
    }

    /// Whether the visual bell flash is currently active (wall clock).
    #[must_use]
    pub fn visual_bell_active(&self) -> bool {
        self.visual_bell_active_at(std::time::Instant::now())
    }

    /// Applies the bell/notification policy to one `BEL` (CTX-0577).
    ///
    /// The event itself already crossed to the bounded cold queue (the
    /// plugin-visible observation is unchanged); this only decides the
    /// user-visible surface. Rate-limited under `RC-8`; an audible-mode
    /// request additionally rings the installed
    /// [`bitty_platform::BellSink`] (counted delivered/undelivered, never
    /// blocking). Returns `true` when the visual flash was (re)armed.
    pub(super) fn apply_bell_policy(&mut self, now: std::time::Instant) -> bool {
        if self.bell_mode == bell::BellMode::Off {
            return false;
        }
        if !self.bell_limiter.admit_at(now) {
            self.bell_rate_dropped = self.bell_rate_dropped.saturating_add(1);
            return false;
        }
        if self.bell_mode.audible() {
            self.audible_bell_requests = self.audible_bell_requests.saturating_add(1);
            let outcome = self.bell_sink.as_ref().map(|sink| sink.ring());
            match outcome {
                Some(bitty_platform::OsDeliveryOutcome::Delivered) => {
                    self.audible_bell_delivered = self.audible_bell_delivered.saturating_add(1);
                }
                _ => {
                    self.audible_bell_undelivered = self.audible_bell_undelivered.saturating_add(1);
                }
            }
        }
        if self.bell_mode.visual() {
            self.bell_flash_at = Some(now);
            self.pending_full_redraw = true;
            true
        } else {
            false
        }
    }

    /// Applies the bell/notification policy to one `OSC 9` / `OSC 777` /
    /// Kitty `OSC 99` (assembled) request (CTX-0577/CTX-1008). Returns `true`
    /// when the notification was admitted into the bounded queue.
    ///
    /// An admitted notification is additionally handed to the platform bridge
    /// at admission time (CTX-1178), so desktop delivery never waits behind
    /// the one-banner-at-a-time in-grid queue. Delivery is counted
    /// ([`Self::notifications_os_delivered`] /
    /// [`Self::notifications_os_undelivered`]) and never blocks.
    pub(super) fn apply_notification_policy(
        &mut self,
        notification: &bitty_vt::Notification,
        now: std::time::Instant,
    ) -> bool {
        if !self.osc_notification_allowed {
            self.notifications_denied = self.notifications_denied.saturating_add(1);
            return false;
        }
        if !self.bell_limiter.admit_at(now) {
            self.bell_rate_dropped = self.bell_rate_dropped.saturating_add(1);
            return false;
        }
        // Show immediately when no banner is live, so an admitted
        // notification is never silently parked until a frame arrives; queue
        // it otherwise (the present path advances the queue on expiry).
        let admitted = if self.notification_banner_at(now).is_none() {
            self.show_notification_banner(notification, now).is_some()
        } else {
            self.notifications.push(notification.clone())
        };
        if admitted {
            self.deliver_notification_to_os(notification, now);
        }
        admitted
    }

    /// Applies the notification policy to one Kitty `OSC 99` chunk
    /// (CTX-1008, issue #1763; CTX-1011 session-binds assembly for #1775).
    /// Returns `true` when the chunk completed a group admitted into the
    /// bounded queue.
    ///
    /// Intermediate (`d=0`) chunks buffer in the bounded assembler keyed by
    /// the originating drain (`kitty_origin`: `None` primary, `Some` pane)
    /// plus its session epoch and the wire `i=`, and return `false`. Denied
    /// chunks (no consent) are counted and never buffered, so hostile output
    /// cannot pin assembler memory without consent. Completed groups flow
    /// through [`Self::apply_notification_policy`] (RC-8 plus the bridge
    /// defensive cap, bounded queue, banner).
    pub(super) fn apply_kitty_chunk_policy(
        &mut self,
        chunk: &bitty_vt::KittyNotificationChunk,
        now: std::time::Instant,
    ) -> bool {
        if !self.osc_notification_allowed {
            self.notifications_denied = self.notifications_denied.saturating_add(1);
            return false;
        }
        let stream = bell::KittyStreamId::from_origin(self.kitty_origin);
        let Some(notification) = self.kitty_assembler.push_chunk(stream, chunk) else {
            return false;
        };
        self.apply_notification_policy(&notification, now)
    }

    /// Admits one grant-gated plugin notification into the bounded banner
    /// surface (CTX-1033, issue #1827) **and** hands it to the OS. Returns
    /// `true` when the notification reached the banner or the bounded queue.
    ///
    /// This is the explicit `bitty.notify.show` path only: the application
    /// drains
    /// [`crate::plugin_runtime::PluginRuntime::drain_notifications`] once per
    /// tick and feeds each entry here, so `bitty.notify.show` output (for
    /// example `devtools:plugins`) paints on a real host through the same
    /// one-banner-at-a-time in-grid surface plus the bridge-dispatched OS
    /// hand-off the terminal-originated notifications use. No consent gate: the
    /// `platform.notify` grant was already enforced when the plugin queued
    /// the entry, and safe mode never creates the originating VM.
    ///
    /// Host-generated command results must use
    /// [`Self::admit_plugin_banner_notification`] instead: routine plugin
    /// use never reaches the desktop (issue #2336).
    ///
    /// Bounded and non-blocking: at most one `RC-8` limiter admission plus
    /// one bounded queue push per call. Over-ceiling calls are dropped and
    /// counted in [`Self::plugin_notifications_dropped`] (and in the shared
    /// [`Self::bell_rate_dropped`]); queue-full calls are dropped and
    /// counted in [`Self::plugin_notifications_dropped`] (and in the shared
    /// [`Self::notifications_queue_dropped`]); empty-after-sanitize calls
    /// are refused without counting. Admitted notifications reach the OS
    /// through the platform bridge inline, counted delivered/undelivered
    /// exactly like the terminal path and never blocking. Plugin text is untrusted display data:
    /// sanitized and single-line bounded before painting, never executed.
    pub fn admit_plugin_notification(
        &mut self,
        title: &str,
        body: &str,
        now: std::time::Instant,
    ) -> bool {
        self.admit_plugin_notice(title, body, now, true)
    }

    /// Admits one host-generated plugin notice into the bounded in-grid
    /// banner surface **without** any OS hand-off (issue #2336).
    ///
    /// Command-result surfacing (`TerminalApp::surface_dispatch_result`) uses
    /// this path: invoking a plugin command is routine use, so its return
    /// value may paint in the terminal banner but must never raise a desktop
    /// notification. Only an explicit `bitty.notify.show` (drained through
    /// [`Self::admit_plugin_notification`]) or a documented failure class may
    /// reach the OS.
    ///
    /// Rate limiting, queueing, sanitization, and drop accounting match
    /// [`Self::admit_plugin_notification`]; only the platform delivery is
    /// absent, so no delivered/undelivered counter moves.
    pub fn admit_plugin_banner_notification(
        &mut self,
        title: &str,
        body: &str,
        now: std::time::Instant,
    ) -> bool {
        self.admit_plugin_notice(title, body, now, false)
    }

    /// Shared admission for plugin notices: sanitize, rate-limit, and
    /// paint/queue on the bounded banner, optionally handing the admitted
    /// notification to the OS.
    fn admit_plugin_notice(
        &mut self,
        title: &str,
        body: &str,
        now: std::time::Instant,
        deliver_os: bool,
    ) -> bool {
        let clean_title = bell::sanitize_notification_text(title);
        let clean_body = bell::sanitize_notification_text(body);
        if clean_title.is_empty() && clean_body.is_empty() {
            return false;
        }
        if !self.bell_limiter.admit_at(now) {
            self.bell_rate_dropped = self.bell_rate_dropped.saturating_add(1);
            self.plugin_notifications_dropped = self.plugin_notifications_dropped.saturating_add(1);
            return false;
        }
        let notification = Notification {
            source: NotificationSource::Plugin,
            title: if clean_title.is_empty() {
                None
            } else {
                Some(BoundedString::new(clean_title))
            },
            body: BoundedString::new(clean_body),
        };
        // Show immediately when no banner is live, so an admitted plugin
        // notice is never silently parked until a frame arrives; queue it
        // otherwise (the present path advances the queue on expiry).
        let admitted = if self.notification_banner_at(now).is_none() {
            self.show_notification_banner(&notification, now).is_some()
        } else {
            self.notifications.push(notification.clone())
        };
        if admitted {
            if deliver_os {
                self.deliver_notification_to_os(&notification, now);
            }
        } else {
            self.plugin_notifications_dropped = self.plugin_notifications_dropped.saturating_add(1);
        }
        admitted
    }

    /// Hands one admitted notification to the OS through the platform bridge
    /// (CTX-1178, issue #1998): the single rate/dispatch path for the
    /// notification stream.
    ///
    /// Fail-closed: with the default fail-closed backend the notification
    /// still shows in the bounded in-grid banner, and the miss is counted in
    /// [`Self::notifications_os_undelivered`]. Over-ceiling events trip the
    /// bridge defensive cap here and are additionally counted in
    /// [`Self::bell_rate_dropped`]: the banner already admitted them under
    /// Core `RC-8`, so only the OS hand-off is refused, never the in-app
    /// surface.
    fn deliver_notification_to_os(
        &mut self,
        notification: &bitty_vt::Notification,
        now: std::time::Instant,
    ) {
        let title = notification
            .title
            .as_ref()
            .map_or("", |title| title.as_str());
        let bridge_notification =
            bitty_platform_services::DesktopNotification::new(title, notification.body.as_str());
        if bridge_notification.is_empty() {
            return;
        }
        let outcome = self
            .notification_bridge
            .notify_parsed_at(&bridge_notification, now);
        match outcome {
            bitty_platform_services::DeliveryOutcome::Delivered => {
                self.notifications_os_delivered = self.notifications_os_delivered.saturating_add(1);
            }
            bitty_platform_services::DeliveryOutcome::Skipped(
                bitty_platform_services::SkipReason::RateLimited,
            ) => {
                self.bell_rate_dropped = self.bell_rate_dropped.saturating_add(1);
                self.notifications_os_undelivered =
                    self.notifications_os_undelivered.saturating_add(1);
            }
            bitty_platform_services::DeliveryOutcome::Skipped(_) => {
                self.notifications_os_undelivered =
                    self.notifications_os_undelivered.saturating_add(1);
            }
            bitty_platform_services::DeliveryOutcome::Failed(_) => {
                self.notifications_os_undelivered =
                    self.notifications_os_undelivered.saturating_add(1);
            }
        }
    }

    /// Installs the OS hand-off for audible bells (CTX-0754, issue #1361).
    ///
    /// Production installs [`bitty_platform::OsBellSink`] at startup; tests
    /// install a recording double. `None` restores the fail-closed default.
    pub fn set_bell_sink(&mut self, sink: Option<Box<dyn bitty_platform::BellSink>>) {
        self.bell_sink = sink;
    }

    /// Installs the OS hand-off backend for admitted notifications (CTX-1178,
    /// issue #1998).
    ///
    /// Tests install a recording double; real runs install the per-platform
    /// backend via [`Self::install_platform_notification_backend`].
    /// Installing the fail-closed `NoopBackend` restores the default.
    pub fn set_notification_backend(
        &mut self,
        backend: Box<dyn bitty_platform_services::NotificationBackend>,
    ) {
        self.notification_bridge = bitty_platform_services::NotificationBridge::new(backend);
    }

    /// Installs the per-platform OS notification backend for real runs
    /// (CTX-1178, issue #1998): Linux `notify-send`, macOS `osascript`,
    /// fail-closed elsewhere until a scoped `ffi` decision lands.
    ///
    /// Headless and test-mode runs stay on the fail-closed default, so CI
    /// and deterministic runs never touch the OS.
    pub fn install_platform_notification_backend(&mut self) {
        self.set_notification_backend(bitty_platform_services::platform_backend());
    }

    /// Admitted audible bell requests, whether or not a sink was installed.
    #[must_use]
    pub const fn audible_bell_requests(&self) -> u64 {
        self.audible_bell_requests
    }

    /// Admitted audible bell requests the sink reported as delivered.
    #[must_use]
    pub const fn audible_bell_delivered(&self) -> u64 {
        self.audible_bell_delivered
    }

    /// Admitted audible bell requests not delivered (no sink, skipped, failed).
    #[must_use]
    pub const fn audible_bell_undelivered(&self) -> u64 {
        self.audible_bell_undelivered
    }

    /// Admitted notifications the OS sink reported as delivered.
    #[must_use]
    pub const fn notifications_os_delivered(&self) -> u64 {
        self.notifications_os_delivered
    }

    /// Admitted notifications not delivered (no sink, skipped, failed).
    #[must_use]
    pub const fn notifications_os_undelivered(&self) -> u64 {
        self.notifications_os_undelivered
    }

    /// Observed `BEL` count for plugin telemetry (issue #1828).
    ///
    /// Counts every `BEL` the cold-queue intake observes, regardless of
    /// [`Self::bell_mode`]: `Off` still observes. The app diffs this per
    /// tick and emits at most one coalesced `terminal.bell` per tick.
    #[must_use]
    pub const fn bell_observed(&self) -> u64 {
        self.bell_observed
    }

    /// Live PTY-backed terminal identities for plugin telemetry (issue #1828).
    ///
    /// Sorted `ViewId.0` values: the primary view when [`Self::has_pty`]
    /// holds plus every pane session id, deduplicated. `ViewId`s are
    /// monotonic within a process (never reused), so a diff of two
    /// snapshots yields stable `terminal.opened` / `terminal.closed` sets.
    /// Bounded by the live leaf count. Cold-tick path only.
    #[must_use]
    pub fn live_terminal_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = Vec::new();
        if self.has_pty() {
            if let Some(view) = self.primary_view {
                ids.push(view.0);
            }
        }
        for view in self.pane_sessions.keys() {
            ids.push(view.0);
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Current working-directory reports per live terminal (issue #1828).
    ///
    /// Sorted `(terminal_id, cwd)` pairs for terminals whose grid reports
    /// one (`OSC 7`; parser-bounded). Terminals without a report are absent;
    /// a removed pair means the report cleared or the terminal closed (the
    /// closed set is authoritative for the latter). Cold-tick path only;
    /// callers truncate values to their envelope bound before emitting.
    #[must_use]
    pub fn terminal_cwds(&self) -> Vec<(u64, String)> {
        let mut out: Vec<(u64, String)> = Vec::new();
        if self.has_pty() {
            if let Some(view) = self.primary_view {
                if !self.pane_sessions.contains_key(&view) {
                    if let Some(cwd) = self.state.cwd_report() {
                        out.push((view.0, cwd.to_owned()));
                    }
                }
            }
        }
        for (view, sess) in &self.pane_sessions {
            if let Some(cwd) = sess.state.cwd_report() {
                out.push((view.0, cwd.to_owned()));
            }
        }
        out.sort_by_key(|(id, _)| *id);
        out
    }

    /// Current working directory of the primary grid, when reported.
    #[must_use]
    pub fn primary_cwd(&self) -> Option<String> {
        self.state.cwd_report().map(str::to_owned)
    }

    /// Current working directory of one pane session, when reported.
    #[must_use]
    pub fn pane_cwd(&self, view: &ViewId) -> Option<String> {
        self.pane_sessions
            .get(view)
            .and_then(|sess| sess.state.cwd_report())
            .map(str::to_owned)
    }

    /// Promotes the next queued notification to the visible banner once the
    /// current banner has expired (CTX-0577).
    ///
    /// Deterministic virtual-clock seam: the present path calls it with the
    /// frame instant, and tests drive banner rotation without sleeping.
    pub fn advance_notification_banner_at(&mut self, now: std::time::Instant) -> bool {
        if self.notification_banner_at(now).is_some() {
            return false;
        }
        let Some(notification) = self.notifications.pop_front() else {
            return false;
        };
        self.show_notification_banner(&notification, now).is_some()
    }

    /// Shows one notification as the banner, replacing any current banner.
    pub(super) fn show_notification_banner(
        &mut self,
        notification: &bitty_vt::Notification,
        now: std::time::Instant,
    ) -> Option<String> {
        let text = bell::notification_banner_text(notification);
        if text.is_empty() {
            return None;
        }
        self.notification_banner = Some((text.clone(), now));
        self.pending_full_redraw = true;
        Some(text)
    }

    /// Visible notification banner text at `now`, expiring after
    /// [`bell::NOTIFICATION_BANNER_DURATION`]. Never-silent while a banner is
    /// live, and never a persistent surface.
    #[must_use]
    pub fn notification_banner_at(&self, now: std::time::Instant) -> Option<String> {
        let (text, since) = self.notification_banner.as_ref()?;
        if now.saturating_duration_since(*since) >= bell::NOTIFICATION_BANNER_DURATION {
            return None;
        }
        Some(text.clone())
    }

    /// Visible notification banner text now (wall clock).
    #[must_use]
    pub fn notification_banner(&self) -> Option<String> {
        self.notification_banner_at(std::time::Instant::now())
    }

    /// Clears an expired notification banner and returns whether it did.
    pub(super) fn expire_notification_banner(&mut self, now: std::time::Instant) -> bool {
        let expired = self.notification_banner.as_ref().is_some_and(|(_, since)| {
            now.saturating_duration_since(*since) >= bell::NOTIFICATION_BANNER_DURATION
        });
        if expired {
            self.notification_banner = None;
        }
        expired
    }

    /// Clears the visual bell flash once its bounded window has elapsed and
    /// returns whether this call performed the expiration (CTX-0577 review
    /// PX-3067).
    ///
    /// Without this the flash only stopped painting lazily when some other
    /// event happened to present a frame; on a quiet window it persisted
    /// indefinitely, contradicting the bounded-surface contract.
    pub(super) fn expire_bell_flash(&mut self, now: std::time::Instant) -> bool {
        let expired = self
            .bell_flash_at
            .is_some_and(|since| now.saturating_duration_since(since) >= bell::BELL_FLASH_DURATION);
        if expired {
            self.bell_flash_at = None;
        }
        expired
    }

    /// Earliest instant either bounded bell/notification surface needs to
    /// change, if any (CTX-0577 review PX-3067).
    ///
    /// The app event loop arms a timed wake at this instant
    /// (`EventContext::set_wait_until`) so expiry happens on time even when
    /// no PTY bytes or layout change arrive. `None` when neither surface is
    /// live, so an idle window keeps zero periodic wakeups (PB-7).
    #[must_use]
    pub fn bell_notification_deadline(&self) -> Option<std::time::Instant> {
        let flash = self
            .bell_flash_at
            .map(|since| since + bell::BELL_FLASH_DURATION);
        let banner = self
            .notification_banner
            .as_ref()
            .map(|(_, since)| *since + bell::NOTIFICATION_BANNER_DURATION);
        match (flash, banner) {
            (Some(f), Some(b)) => Some(f.min(b)),
            (Some(f), None) => Some(f),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    // ------------------------------------------------------------------
    // M1 protocol state (CTX-0380 synchronized updates, CTX-0381 dynamic colors)
    // ------------------------------------------------------------------

    /// Whether any visible grid currently has synchronized updates active
    /// (`DECSET 2026`, CTX-0380).
    ///
    /// The primary state and every split-pane session own independent mode
    /// registers, so the presentation path checks all of them: a pane that
    /// enabled the mode defers its own atomic redraw exactly like the
    /// primary grid. Bounding the deferral window is the present path's job
    /// (see [`SYNC_UPDATE_DEFER_TIMEOUT`]).
    #[must_use]
    pub fn synchronized_update_active(&self) -> bool {
        // Issue #3122: scope the presentation hold to sessions visible in the
        // active workspace (tiling tree, detached floats, or window-global
        // pins) AND actually painted by their owning view (`paints_primary_grid`
        // for the primary state, so a primary grid covered by a `PaneSession`
        // cannot hold presentation). Account for `self.kitty_origin` when
        // queried inside `handle_pane_bytes`, where `self.state` and the active
        // pane session's `state` are temporarily swapped.
        let swapped_pane = self.kitty_origin.map(ViewId::new);
        let primary_state = swapped_pane
            .and_then(|id| self.pane_sessions.get(&id))
            .map_or(&self.state, |session| &session.state);
        let primary_visible = self
            .primary_view
            .is_some_and(|id| self.find_view(id).is_some() && self.paints_primary_grid(&id));
        (primary_visible && primary_state.modes().synchronized_update)
            || self.pane_sessions.iter().any(|(id, session)| {
                let state = if swapped_pane == Some(*id) {
                    &self.state
                } else {
                    &session.state
                };
                self.find_view(*id).is_some() && state.modes().synchronized_update
            })
    }

    /// Allows or denies `OSC 10`/`OSC 11` and `OSC 4` dynamic color sets
    /// (CTX-0381, CTX-0392).
    ///
    /// Capability-gated and default-deny, mirroring OSC 52 writes: untrusted
    /// PTY output can never repaint the default fg/bg or the 256-entry
    /// palette unless the embedder grants this explicitly. Queries are
    /// read-only and stay answered from the resolved palette either way.
    /// One flag gates both families (the accepted shared gating): `OSC 4`
    /// sets ride the same capability as `OSC 10`/`OSC 11`.
    pub fn set_osc_color_set_allowed(&mut self, allowed: bool) {
        self.osc_color_set_allowed = allowed;
    }

    /// Whether `OSC 10`/`OSC 11`/`OSC 4` sets are currently allowed
    /// (CTX-0381, CTX-0392).
    #[must_use]
    pub fn osc_color_set_allowed(&self) -> bool {
        self.osc_color_set_allowed
    }

    /// Active default foreground: dynamic `OSC 10` override or resolved
    /// theme color (CTX-0381), as opaque RGBA.
    #[must_use]
    pub fn active_foreground(&self) -> [u8; 4] {
        match self.dynamic_foreground {
            Some([r, g, b]) => [r, g, b, 0xFF],
            None => self.config.theme.foreground,
        }
    }

    /// Active default background: dynamic `OSC 11` override or resolved
    /// theme color (CTX-0381), as opaque RGBA.
    #[must_use]
    pub fn active_background(&self) -> [u8; 4] {
        match self.dynamic_background {
            Some([r, g, b]) => [r, g, b, 0xFF],
            None => self.config.theme.background,
        }
    }

    /// Returns the active cursor color: OSC 12 override or theme default (CTX-0820).
    #[must_use]
    pub fn active_cursor_color(&self) -> [u8; 4] {
        match self.dynamic_cursor {
            Some([r, g, b]) => [r, g, b, 0xFF],
            None => self.config.theme.cursor,
        }
    }

    /// Applies an authorized `OSC 10`/`OSC 11` set and forces a repaint.
    ///
    /// The default fg/bg live on the renderer/surface palettes, so the
    /// override is installed there as well as retained for query replies;
    /// `pending_full_redraw` makes default-colored cells repaint on the next
    /// frame.
    pub(crate) fn apply_osc_color(&mut self, target: bitty_vt::DynamicColorTarget, rgb: [u8; 3]) {
        match target {
            bitty_vt::DynamicColorTarget::Foreground => self.dynamic_foreground = Some(rgb),
            bitty_vt::DynamicColorTarget::Background => self.dynamic_background = Some(rgb),
            bitty_vt::DynamicColorTarget::Cursor => self.dynamic_cursor = Some(rgb),
        }
        let palette = bitty_render::ThemePalette {
            foreground: self.active_foreground(),
            background: self.active_background(),
            ..self.config.theme
        };
        self.renderer.set_theme_palette(palette);
        self.surface.set_theme_palette(palette);
        self.pending_full_redraw = true;
    }

    /// Active palette entry for `index` (CTX-0392 OSC 4): the live override
    /// when present, else the base custom/preset ANSI / cube / ramp.
    ///
    /// Reads through the fixed 256-entry dynamic layer on the resolved
    /// theme palette, so custom palettes, presets, and OSC 4 overrides
    /// compose in one place. Used for query replies; rendering resolves the
    /// same way via `palette_rgb_in`.
    #[must_use]
    pub fn active_palette_color(&self, index: u8) -> [u8; 3] {
        bitty_render::grid::palette_rgb_in(&self.config.theme, index)
    }

    /// Applies one authorized `OSC 4` set and forces a repaint (CTX-0392).
    ///
    /// The override is installed on the resolved theme palette's fixed
    /// 256-entry dynamic layer (no growth, index-addressed) as well as on
    /// the renderer/surface palettes; `pending_full_redraw` makes
    /// indexed-colored cells repaint on the next frame. Out-of-range
    /// indices are unrepresentable (`u8`), so no bounds check can fail.
    pub(crate) fn apply_osc_palette(&mut self, index: u8, rgb: [u8; 3]) {
        self.config.theme.dynamic[index as usize] = Some(rgb);
        let palette = self.config.theme;
        self.renderer.set_theme_palette(palette);
        self.surface.set_theme_palette(palette);
        self.pending_full_redraw = true;
    }

    // ------------------------------------------------------------------
    // Keyboard input (CTX-0057) — winit → owned KeyEvent → legacy VT bytes → PTY
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // Selection and clipboard (CTX-0059) — winit/arboard with headless fallback
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // Scrollback search and selection persistence (CTX-0060) — headless
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // Scrollback search UI integration (CTX-0061) — headless
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // Plugin-host wiring (CTX-0027) — draft, headless, no window/GPU/Lua
    // ------------------------------------------------------------------

    // ── grant / command stubs (headless, no file I/O) ───────────────────

    // ── interception routing (open points, cold-path synchronous) ─────────

    // ------------------------------------------------------------------
    // Layout + Focus ownership (CTX-0023)
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // Per-pane shell sessions (CTX-0176)
    // ------------------------------------------------------------------
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn present_initial_clear_returns_false_without_owned_gpu() {
        let rt = Runtime::with_defaults().expect("headless runtime builds");
        assert!(!rt.has_gpu());
        assert!(!rt.present_initial_clear());
    }

    #[test]
    fn present_window_clear_returns_false_without_owned_gpu() {
        let rt = Runtime::with_defaults().expect("headless runtime builds");
        assert!(!rt.has_gpu());
        assert!(!rt.present_window_clear(bitty_platform::WindowId::from_raw_public(2)));
    }
}
