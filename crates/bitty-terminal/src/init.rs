//! `bitty init` opt-in setup wizard (#243, CTX-0149).

use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use bitty_runtime::plugin_runtime::{PluginRecord, load_index};

use crate::cli::Args;
#[cfg(not(windows))]
use crate::spawn::FALLBACK_SHELL;

/// Maximum prompt attempts per wizard step before aborting. Bounded so piped
/// garbage or a stuck key can never spin the wizard forever.
pub(crate) const INIT_MAX_ATTEMPTS: usize = 3;

/// Default generated profile name (CTX-1404 / issue #2187).
pub(crate) const DEFAULT_PROFILE_NAME: &str = "default";

/// Subdirectory under the active configuration root holding retained `.bak` copies.
pub(crate) const CONFIG_BACKUP_DIR_NAME: &str = ".backups";

/// Default maximum visible option rows in `bitty init` interactive pickers
/// when terminal height cannot be queried or fits comfortably.
const INIT_PICKER_DEFAULT_MAX_VISIBLE: usize = 10;

/// Minimum visible option rows even in very short terminal windows.
///
/// Read only by the Unix live-terminal clamp: non-Unix binaries fall back to
/// `INIT_PICKER_DEFAULT_MAX_VISIBLE`, hence the dead-code allowance there.
#[cfg_attr(not(unix), allow(dead_code))]
const INIT_PICKER_MIN_VISIBLE: usize = 3;

/// Lines reserved for the picker header, hint, preview, typed row, and
/// completed-step banner so the rendered frame stays inside the viewport.
///
/// Same Unix-only read site as `INIT_PICKER_MIN_VISIBLE`.
#[cfg_attr(not(unix), allow(dead_code))]
const INIT_PICKER_CHROME_ROWS: usize = 8;

/// Bounded collision search for a recoverable `.bak` sibling.
const INIT_MAX_BACKUP_ATTEMPTS: u32 = 100;

/// Bounded collision search for an exclusive temporary sibling.
const INIT_MAX_TEMP_ATTEMPTS: u32 = 16;

/// Process-local suffix source for atomic temporary siblings.
static INIT_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum accepted stdin line length in bytes (mirrors the config
/// `MAX_LINE_BYTES` posture: overlong lines are truncated, never unbounded).
pub(crate) const INIT_MAX_LINE_BYTES: usize = 4096;

/// Common shells probed in order when building the shell menu on Unix.
///
/// Windows builds the menu from [`INIT_WINDOWS_SHELLS`] instead, so this list
/// is intentionally unused there (`bitty#3310`).
#[cfg_attr(windows, allow(dead_code))]
pub(crate) const INIT_COMMON_SHELLS: &[&str] = &[
    "/bin/bash",
    "/usr/bin/bash",
    "/bin/zsh",
    "/usr/bin/zsh",
    "/usr/bin/fish",
    "/bin/fish",
    "/bin/sh",
];

/// Common shells probed in order when building the shell menu on Windows.
///
/// PowerShell 7 comes first so a host that installed it with
/// `winget install --id Microsoft.PowerShell` gets the modern shell by
/// default; Windows PowerShell 5.1 (`powershell.exe`) and the command
/// interpreter every host ships follow. `wsl.exe` launches the default WSL2
/// distribution — a Linux shell with no extra configuration (issue #3310).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const INIT_WINDOWS_SHELLS: &[&str] =
    &["pwsh.exe", "powershell.exe", "cmd.exe", "wsl.exe"];

/// Platform candidate list searched for a shell menu entry.
#[cfg(windows)]
const INIT_PLATFORM_SHELLS: &[&str] = INIT_WINDOWS_SHELLS;
/// Platform candidate list searched for a shell menu entry.
#[cfg(not(windows))]
const INIT_PLATFORM_SHELLS: &[&str] = INIT_COMMON_SHELLS;

/// Last-resort menu entry so the menu is never empty.
///
/// Unix keeps the POSIX fallback; Windows must never offer `/bin/sh` (the
/// bitty#3048 bug), so it names the command interpreter every host has.
#[cfg(windows)]
pub(crate) const INIT_PLATFORM_FALLBACK_SHELL: &str = "cmd.exe";
/// Last-resort menu entry so the menu is never empty.
#[cfg(not(windows))]
pub(crate) const INIT_PLATFORM_FALLBACK_SHELL: &str = FALLBACK_SHELL;

/// Keybinding preset choice (the vim step, CTX-0149 owner note).
///
/// The shipped defaults are already the Alt-as-Mod vim-style map (CTX-0178:
/// `Alt+h/j/k/l`, `Alt+1..9`, `Alt+u/i`, ...). `Default` leaves them
/// implicit (no `keymaps` section written); `Vim` writes the same map
/// explicitly as a tweakable starting point for vim users. Both agree by
/// construction: the explicit block is rendered FROM
/// [`bitty_config::keymap::DEFAULT_KEYMAPS`], never copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitKeyPreset {
    /// Shipped defaults apply; write no `keymaps` section.
    Default,
    /// Write the shipped map explicitly (one-click vim defaults).
    Vim,
}

/// First-class named profile preset seeded by `bitty init --profile NAME`
/// (issue #2371).
///
/// A preset is a deterministic seed: it never prompts (no TTY or `--yes`
/// required), never consults the environment for a shell path, and never
/// activates the profile it writes. Every other valid name keeps the ordinary
/// generated defaults (interactive wizard, or `--yes` defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitProfilePreset {
    /// Smallest seeded profile: only `theme`, everything else ships.
    Minimal,
    /// Generated defaults with the dark theme family (`bitty-dark` alias).
    Dark,
    /// Generated defaults with a light theme family preset.
    Light,
}

/// Concrete light preset used by [`InitProfilePreset::Light`].
///
/// The theme registry has no selectable `light` category alias (selection is
/// by name), so the preset pins the neutral GitHub light palette instead of
/// inventing a registry name. `bitty list themes` lists it.
pub(crate) const PROFILE_LIGHT_THEME: &str = "github-light";

impl InitProfilePreset {
    /// Parses a reserved preset name. Matching is exact and lowercase; any
    /// other valid profile name remains a custom generated profile.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "minimal" => Some(Self::Minimal),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }

    /// Canonical reserved profile name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    /// Theme seeded by this preset.
    fn theme(self) -> &'static str {
        match self {
            Self::Minimal | Self::Dark => bitty_config::theme::DARK_THEME_ALIAS,
            Self::Light => PROFILE_LIGHT_THEME,
        }
    }
}

/// Wizard answers: pure data, rendered to `init.lua` by [`render_init_lua`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InitAnswers {
    /// `terminal.shell` override; `None` leaves the startup default
    /// (`$SHELL` or `/bin/sh`).
    pub(crate) shell: Option<String>,
    /// `appearance.theme` value (always a known preset name).
    pub(crate) theme: String,
    /// `font.family` (trimmed, non-empty).
    pub(crate) font_family: String,
    /// `font.size` in points, within `(0, 128]`.
    pub(crate) font_size: f32,
    /// `decoration.gaps_in` in logical px, within `0..=32`.
    pub(crate) gaps_in: u32,
    /// `decoration.gaps_out` in logical px, within `0..=32`.
    pub(crate) gaps_out: u32,
    /// `decoration.border` in logical px, within `0..=8`.
    pub(crate) border: u32,
    /// `decoration.radius` in logical px, within `0..=16`.
    pub(crate) radius: u32,
    /// `terminal.scrollback` lines, within `0..=100000`.
    pub(crate) scrollback: u32,
    /// Top-level `close_confirm` mode.
    pub(crate) close_confirm: bitty_config::CloseConfirm,
    /// Keybinding preset choice.
    pub(crate) key_preset: InitKeyPreset,
}

/// Explicit value-flag answers (`bitty init --theme … --scrollback …`).
///
/// Parsed and validated ONCE by [`init_overrides_from_args`] with the same
/// fail-closed step parsers the interactive wizard uses, so an explicit flag
/// and an interactive answer can never disagree on validity. `None` means
/// "the flag was absent; ask (interactive) or take the default (`--yes`)".
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct InitOverrides {
    /// `--theme NAME` answer.
    pub(crate) theme: Option<String>,
    /// `--font-family NAME` answer.
    pub(crate) font_family: Option<String>,
    /// `--font-size PTS` answer.
    pub(crate) font_size: Option<f32>,
    /// `--scrollback LINES` answer.
    pub(crate) scrollback: Option<u32>,
    /// `--close-confirm MODE` answer.
    pub(crate) close_confirm: Option<bitty_config::CloseConfirm>,
    /// `--gaps-in PX` answer.
    pub(crate) gaps_in: Option<u32>,
    /// `--gaps-out PX` answer.
    pub(crate) gaps_out: Option<u32>,
    /// `--border PX` answer.
    pub(crate) border: Option<u32>,
    /// `--radius PX` answer.
    pub(crate) radius: Option<u32>,
    /// `--plugins a,b` answer (CTX-1132, #1913): explicit first-batch bundled
    /// ids. `None` means absent (prompt in TTY, none with `--yes`); `Some`
    /// (possibly empty via `--no-plugins`) skips the prompt.
    pub(crate) plugins: Option<Vec<String>>,
    /// `--with-components` / `--no-*` answer (CTX-1132, #1913): component-seed
    /// opt-in. `None` means absent (prompt when plugins are selected in TTY,
    /// off with `--yes`); `Some` skips the prompt.
    pub(crate) with_components: Option<bool>,
    /// `--print-shell-init` / `--no-*` answer (CTX-1132, #1913): shell-init
    /// handoff. `None` means absent (default prints); `Some(false)` suppresses.
    pub(crate) print_shell_init: Option<bool>,
}

/// Validates and normalizes one shell path: trims, rejects empty,
/// overlong, and control-character input (fail-closed; a shell path with
/// controls is never written into the config).
pub(crate) fn init_clean_shell(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("shell must not be empty".to_string());
    }
    if trimmed.len() > bitty_config::types::MAX_SHELL_LEN {
        return Err(format!(
            "shell path must be <= {} bytes",
            bitty_config::types::MAX_SHELL_LEN
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("shell path must not contain control characters".to_string());
    }
    Ok(trimmed.to_string())
}

/// Sane non-interactive defaults for `--yes`: `$SHELL` when it is a clean
/// path (else unset so startup falls back), the dark preset, the shipped font
/// default, the shipped decoration geometry, the shipped scrollback, the
/// default close-confirm mode, and the implicit shipped keymap defaults.
pub(crate) fn init_yes_defaults(shell_env: Option<&str>) -> InitAnswers {
    let shell = shell_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| init_clean_shell(s).ok());
    InitAnswers {
        shell,
        theme: bitty_config::theme::DARK_THEME_ALIAS.to_string(),
        font_family: bitty_config::types::DEFAULT_FONT_FAMILY.to_string(),
        font_size: bitty_config::types::DEFAULT_FONT_SIZE,
        gaps_in: bitty_config::types::DEFAULT_DECORATION_GAPS_IN_PX,
        gaps_out: bitty_config::types::DEFAULT_DECORATION_GAPS_OUT_PX,
        border: bitty_config::types::DEFAULT_DECORATION_BORDER_PX,
        radius: bitty_config::types::DEFAULT_DECORATION_RADIUS_PX,
        scrollback: bitty_config::types::TerminalConfig::default().scrollback,
        close_confirm: bitty_config::types::DEFAULT_CLOSE_CONFIRM,
        key_preset: InitKeyPreset::Default,
    }
}

/// Deterministic answers for one first-class preset (`bitty init --profile
/// minimal|dark|light`): generated defaults with the preset theme and no
/// environment-derived shell path, so the bytes never depend on the host.
pub(crate) fn init_preset_answers(preset: InitProfilePreset) -> InitAnswers {
    let mut answers = init_yes_defaults(None);
    answers.theme = preset.theme().to_string();
    answers
}

/// Parses and validates the explicit value flags into [`InitOverrides`].
///
/// Every value goes through the same fail-closed step parser the interactive
/// wizard uses; the first invalid value aborts the whole run with a message
/// naming the flag. Init-only flags present without a value fail closed
/// (their empty raw is an error, never a silent default).
pub(crate) fn init_overrides_from_args(args: &Args) -> Result<InitOverrides, String> {
    let mut out = InitOverrides::default();
    if let Some(raw) = args.theme.as_deref().filter(|v| !v.trim().is_empty()) {
        out.theme = Some(init_parse_theme_answer(raw)?);
    }
    if let Some(raw) = args.font_family.as_deref().filter(|v| !v.trim().is_empty()) {
        out.font_family = Some(init_parse_font_family_answer(raw)?);
    }
    if let Some(raw) = args.font_size.as_deref().filter(|v| !v.trim().is_empty()) {
        out.font_size = Some(init_parse_font_size_answer(raw)?);
    }
    if let Some(raw) = args.init_scrollback.as_deref() {
        if raw.trim().is_empty() {
            return Err("--scrollback needs a line count".to_string());
        }
        out.scrollback = Some(init_parse_scrollback_answer(raw)?);
    }
    if let Some(raw) = args.init_close_confirm.as_deref() {
        if raw.trim().is_empty() {
            return Err("--close-confirm needs a mode".to_string());
        }
        out.close_confirm = Some(init_parse_close_confirm_answer(raw)?);
    }
    if let Some(raw) = args.init_gaps_in.as_deref() {
        if raw.trim().is_empty() {
            return Err("--gaps-in needs a value".to_string());
        }
        out.gaps_in = Some(init_parse_decoration_answer(
            raw,
            "gaps_in",
            bitty_config::types::MAX_DECORATION_GAP_PX,
            bitty_config::types::DEFAULT_DECORATION_GAPS_IN_PX,
        )?);
    }
    if let Some(raw) = args.init_gaps_out.as_deref() {
        if raw.trim().is_empty() {
            return Err("--gaps-out needs a value".to_string());
        }
        out.gaps_out = Some(init_parse_decoration_answer(
            raw,
            "gaps_out",
            bitty_config::types::MAX_DECORATION_GAP_PX,
            bitty_config::types::DEFAULT_DECORATION_GAPS_OUT_PX,
        )?);
    }
    if let Some(raw) = args.init_border.as_deref() {
        if raw.trim().is_empty() {
            return Err("--border needs a value".to_string());
        }
        out.border = Some(init_parse_decoration_answer(
            raw,
            "border",
            bitty_config::types::MAX_DECORATION_BORDER_PX,
            bitty_config::types::DEFAULT_DECORATION_BORDER_PX,
        )?);
    }
    if let Some(raw) = args.init_radius.as_deref() {
        if raw.trim().is_empty() {
            return Err("--radius needs a value".to_string());
        }
        out.radius = Some(init_parse_decoration_answer(
            raw,
            "radius",
            bitty_config::types::MAX_DECORATION_RADIUS_PX,
            bitty_config::types::DEFAULT_DECORATION_RADIUS_PX,
        )?);
    }
    // CTX-1132 (#1913): `--no-plugins` wins over `--plugins` (explicit none
    // for scripted setups); otherwise `--plugins` validates fail-closed
    // against the bundled source.
    if args.init_no_plugins {
        out.plugins = Some(Vec::new());
    } else if let Some(raw) = args.init_plugins.as_deref() {
        out.plugins = Some(init_parse_plugins_flag(raw)?);
    }
    if let Some(value) = args.init_with_components {
        out.with_components = Some(value);
    }
    if let Some(value) = args.init_print_shell_init {
        out.print_shell_init = Some(value);
    }
    Ok(out)
}

/// Value flags that only seed wizard answers for [`init_overrides_from_args`].
///
/// `--migrate` copies the legacy bytes verbatim and can never apply them, so
/// the dispatch refuses them instead of silently discarding a requested value
/// (#2349).
fn init_migrate_value_flags(overrides: &InitOverrides) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if overrides.theme.is_some() {
        flags.push("--theme");
    }
    if overrides.font_family.is_some() {
        flags.push("--font-family");
    }
    if overrides.font_size.is_some() {
        flags.push("--font-size");
    }
    if overrides.scrollback.is_some() {
        flags.push("--scrollback");
    }
    if overrides.close_confirm.is_some() {
        flags.push("--close-confirm");
    }
    if overrides.gaps_in.is_some() {
        flags.push("--gaps-in");
    }
    if overrides.gaps_out.is_some() {
        flags.push("--gaps-out");
    }
    if overrides.border.is_some() {
        flags.push("--border");
    }
    if overrides.radius.is_some() {
        flags.push("--radius");
    }
    flags
}

/// Applies validated value-flag overrides to `answers` (CLI wins).
pub(crate) fn init_apply_overrides(answers: &mut InitAnswers, overrides: &InitOverrides) {
    if let Some(v) = &overrides.theme {
        answers.theme.clone_from(v);
    }
    if let Some(v) = &overrides.font_family {
        answers.font_family.clone_from(v);
    }
    if let Some(v) = overrides.font_size {
        answers.font_size = v;
    }
    if let Some(v) = overrides.scrollback {
        answers.scrollback = v;
    }
    if let Some(v) = overrides.close_confirm {
        answers.close_confirm = v;
    }
    if let Some(v) = overrides.gaps_in {
        answers.gaps_in = v;
    }
    if let Some(v) = overrides.gaps_out {
        answers.gaps_out = v;
    }
    if let Some(v) = overrides.border {
        answers.border = v;
    }
    if let Some(v) = overrides.radius {
        answers.radius = v;
    }
}

/// Builds the shell menu: `$SHELL` first when set, then the common shells
/// that exist, deduplicated. Always ends with the platform fallback so the
/// menu — and its default — is never empty. `exists` is injected so tests
/// stay hermetic (no filesystem).
pub(crate) fn init_shell_candidates(
    shell_env: Option<&str>,
    exists: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |value: &str| {
        let trimmed = value.trim();
        if !trimmed.is_empty() && !out.iter().any(|seen| seen == trimmed) {
            out.push(trimmed.to_string());
        }
    };
    if let Some(env) = shell_env {
        push_unique(env);
    }
    for candidate in INIT_PLATFORM_SHELLS {
        if exists(candidate) {
            push_unique(candidate);
        }
    }
    push_unique(INIT_PLATFORM_FALLBACK_SHELL);
    out
}

/// Menu predicate for "this shell exists on this host".
///
/// Unix menu entries are absolute paths, so a filesystem check is enough.
/// Windows menu entries are bare names (`pwsh.exe`, `cmd.exe`, `wsl.exe`):
/// they must resolve on `PATH`, because a relative-path check would report
/// every one missing and leave only the hardcoded fallback in the menu.
fn init_shell_exists(candidate: &str) -> bool {
    #[cfg(windows)]
    if !candidate.contains(['\\', '/']) {
        return crate::doctor::find_on_path(candidate).is_some();
    }
    std::path::Path::new(candidate).exists()
}

/// Resolves the effective `$SHELL` seed for interactive `bitty init` on the
/// current host (CTX-1755, bitty#3048).
///
/// When `shell_env` carries a non-blank value, it wins verbatim (trimmed)
/// without invoking `platform_default`. When `shell_env` is `None` or blank,
/// `platform_default` supplies the host fallback (on Windows, the resolved
/// `pwsh.exe` / `powershell.exe` / `cmd.exe` from
/// [`crate::spawn::resolve_default_shell`]; on Unix, `Ok(None)` so
/// [`init_shell_candidates`] keeps its existing common-shells + `/bin/sh`
/// menu). The unresolved Windows arm is returned instead of swallowed, so the
/// caller can warn instead of silently re-offering `/bin/sh` (bitty#3048).
pub(crate) fn init_effective_shell_env_for_host(
    shell_env: Option<&str>,
    platform_default: impl FnOnce() -> Result<Option<String>, crate::spawn::UnresolvedDefaultShell>,
) -> Result<Option<String>, crate::spawn::UnresolvedDefaultShell> {
    if let Some(trimmed) = shell_env.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(Some(trimmed.to_string()));
    }
    Ok(platform_default()?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

/// One-line warning for an unresolved platform default (CTX-1755).
///
/// Mirrors the unusable-`$SHELL` warning: names the candidates that were
/// probed (through [`crate::spawn::UnresolvedDefaultShell`]'s `Display`) and
/// states what the run actually does — no `terminal.shell` is written unless
/// the user types a path — so the fallback is never silent again
/// (bitty#3048). The dispatch prints it through its injected output writer,
/// and `init_dispatch_interactive_unresolved_platform_default_leaves_shell_unset`
/// pins the emitted line and the resulting file at the call site.
pub(crate) fn init_unresolved_platform_shell_warning(
    err: &crate::spawn::UnresolvedDefaultShell,
) -> String {
    format!("bitty init: {err}; leaving shell unset unless you type a shell path")
}

#[cfg(windows)]
pub(crate) fn init_platform_default_shell()
-> Result<Option<String>, crate::spawn::UnresolvedDefaultShell> {
    crate::spawn::resolve_default_shell(None, &[], None).map(|resolved| Some(resolved.program))
}

#[cfg(not(windows))]
pub(crate) fn init_platform_default_shell()
-> Result<Option<String>, crate::spawn::UnresolvedDefaultShell> {
    Ok(None)
}

/// Parses one shell-step answer: empty takes the menu default (index 0), a
/// `1`-based number picks a menu entry, anything else is a custom path
/// through [`init_clean_shell`]. Total: every input maps to a value or a
/// repromptable error, never a panic.
pub(crate) fn init_parse_shell_answer(
    raw: &str,
    candidates: &[String],
) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(candidates.first().cloned());
    }
    if let Ok(number) = trimmed.parse::<usize>() {
        if number >= 1 && number <= candidates.len() {
            return Ok(Some(candidates[number - 1].clone()));
        }
        return Err(format!(
            "pick 1..={} or type a shell path",
            candidates.len()
        ));
    }
    init_clean_shell(trimmed).map(Some)
}

/// Parses one font-family-step answer: empty takes the shipped default;
/// otherwise trims, rejects empty, overlong, and control-character input
/// fail-closed (mirrors [`bitty_config::types::FontConfig::validate`]'s
/// family bound so the wizard can never emit a family startup would reject).
pub(crate) fn init_parse_font_family_answer(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(bitty_config::types::DEFAULT_FONT_FAMILY.to_string());
    }
    if trimmed.len() > bitty_config::types::MAX_FONT_FAMILY_LEN {
        return Err(format!(
            "font family must be <= {} bytes",
            bitty_config::types::MAX_FONT_FAMILY_LEN
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("font family must not contain control characters".to_string());
    }
    Ok(trimmed.to_string())
}

/// Parses one scrollback-step answer: empty takes the shipped default,
/// otherwise a `u32` within `0..=100000` (the
/// [`bitty_config::types::TerminalConfig::validate`] bound, so the wizard can
/// never emit a line count startup would reject).
pub(crate) fn init_parse_scrollback_answer(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(bitty_config::types::TerminalConfig::default().scrollback);
    }
    match trimmed.parse::<u32>() {
        Ok(lines) if lines <= bitty_config::types::MAX_TERMINAL_SCROLLBACK => Ok(lines),
        _ => Err(format!(
            "scrollback must be an integer within [0, {}]",
            bitty_config::types::MAX_TERMINAL_SCROLLBACK
        )),
    }
}

/// Parses one close-confirm-step answer: empty/`1` take the default
/// (`when_busy`), `2`/`always` and `3`/`never` select their modes. Anything
/// else reprompts instead of writing a mode startup would only fall back.
pub(crate) fn init_parse_close_confirm_answer(
    raw: &str,
) -> Result<bitty_config::CloseConfirm, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "1" => Ok(bitty_config::types::DEFAULT_CLOSE_CONFIRM),
        "2" | "always" => Ok(bitty_config::CloseConfirm::Always),
        "3" | "never" => Ok(bitty_config::CloseConfirm::Never),
        _ => Err("pick 1 (when_busy), 2 (always), or 3 (never)".to_string()),
    }
}

/// Parses one decoration-scalar-step answer: empty takes `default`,
/// otherwise a `u32` within `0..=max` (the field's shipped bound, so the
/// wizard can never emit a value `DecorationConfig::validate` would reject).
pub(crate) fn init_parse_decoration_answer(
    raw: &str,
    field: &str,
    max: u32,
    default: u32,
) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default);
    }
    match trimmed.parse::<u32>() {
        Ok(value) if value <= max => Ok(value),
        _ => Err(format!("{field} must be an integer within [0, {max}]")),
    }
}

/// Parses one theme-step answer. Empty/`1` take the default (`dark`, the
/// canonical convenience alias). Any built-in preset name or alias resolves
/// to its canonical registry name; anything else reprompts instead of
/// writing a value the resolver would only fall back.
pub(crate) fn init_parse_theme_answer(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "" | "1" | "dark" | "bitty-dark" => Ok(bitty_config::theme::DARK_THEME_ALIAS.to_string()),
        _ => match bitty_config::theme::resolve_theme_with_status(Some(&trimmed)) {
            (theme, bitty_config::theme::ThemeResolution::Named) => Ok(theme.name.to_string()),
            _ => Err("unknown theme; run 'bitty list themes' to see the catalog".to_string()),
        },
    }
}

/// Parses one font-size-step answer: empty takes the default point size,
/// otherwise a finite number within `(0, 128]` (the `FontConfig` bound, so
/// the wizard can never emit a size startup would reject).
pub(crate) fn init_parse_font_size_answer(raw: &str) -> Result<f32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(bitty_config::types::DEFAULT_FONT_SIZE);
    }
    match trimmed.parse::<f32>() {
        Ok(size) if size.is_finite() && size > 0.0 && size <= 128.0 => Ok(size),
        _ => Err("font size must be a number within (0, 128]".to_string()),
    }
}

/// Parses one keybinding-preset-step answer: empty/`1` keeps the implicit
/// shipped defaults, `2`/`vim` writes them explicitly.
pub(crate) fn init_parse_preset_answer(raw: &str) -> Result<InitKeyPreset, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "1" | "default" => Ok(InitKeyPreset::Default),
        "2" | "vim" => Ok(InitKeyPreset::Vim),
        _ => Err("pick 1 (default) or 2 (vim)".to_string()),
    }
}

/// Parses one first-batch plugin-selection answer (CTX-1132, #1913).
///
/// Empty means none. Otherwise a comma-separated list of bundled plugin ids,
/// each validated against the same bundled source `plugin install <id>` uses
/// ([`bitty_plugin_host::bundled::bundled_manifest_for`], no duplicate list):
/// unknown ids fail closed with the valid bundled ids as a hint (same shape
/// as `inspect` diagnostics). Duplicates collapse, order is catalog order.
/// English-only, no network, no secrets.
pub(crate) fn init_parse_plugins_answer(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut seen: Vec<String> = Vec::new();
    for part in trimmed.split(',') {
        let id = part.trim();
        if id.is_empty() {
            continue;
        }
        if id.len() > 256 || id.contains('\0') {
            return Err(format!("unknown plugin '{id}'"));
        }
        let Some(manifest) = bitty_plugin_host::bundled::bundled_manifest_for(id) else {
            let valid = bitty_plugin_host::bundled::bundled_ids_sorted().join(", ");
            let hint = if valid.is_empty() {
                "(none)".to_string()
            } else {
                valid
            };
            return Err(format!("unknown plugin '{id}' (bundled ids: {hint})"));
        };
        // Validate the manifest the same way `plugin install` does, so a
        // corrupt bundled manifest fails closed here instead of recording a
        // hash that install would reject.
        manifest
            .validate()
            .map_err(|error| format!("bundled manifest '{id}' is invalid: {error}"))?;
        let canonical = manifest.identity.id.as_str().to_string();
        if !seen.iter().any(|seen| seen == &canonical) {
            seen.push(canonical);
        }
    }
    // Deterministic catalog order (same as `bundled_ids_sorted`), so
    // `--plugins b,a` and interactive `a,b` record identically.
    let order = bitty_plugin_host::bundled::bundled_ids_sorted();
    seen.sort_by_key(|id| {
        order
            .iter()
            .position(|ordered| ordered == id)
            .unwrap_or(usize::MAX)
    });
    Ok(seen)
}

/// Parses one `--plugins` flag value (CTX-1132, #1913): like
/// [`init_parse_plugins_answer`] but an empty value fails closed (a missing
/// flag value is a usage error, never a silent none; use `--no-plugins` for
/// explicit none).
pub(crate) fn init_parse_plugins_flag(raw: &str) -> Result<Vec<String>, String> {
    if raw.trim().is_empty() {
        return Err("--plugins needs a comma-separated bundled id list".to_string());
    }
    init_parse_plugins_answer(raw)
}

/// Parses one yes/no opt-in answer (component-seed and plugin-fetch gates).
/// Empty means no (fail-closed default); `y`/`yes` means yes, `n`/`no`/empty
/// means no; anything else reprompts.
pub(crate) fn init_parse_yes_no_answer(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "n" | "no" => Ok(false),
        "y" | "yes" => Ok(true),
        _ => Err("answer y or n".to_string()),
    }
}

/// Maps a shell path or name to the canonical `shell-init` shell name
/// (CTX-1132, #1913).
///
/// Takes the basename (`/bin/bash` -> `bash`, `pwsh` stays `pwsh`), then
/// resolves through the same [`crate::completion::CompletionShell`] table
/// `shell-init` uses, so the handoff line and `shell-init` can never disagree
/// on names. Returns the canonical `shell-init` spelling (`bash`, `zsh`,
/// `fish`, `powershell`, `nushell`).
pub(crate) fn init_shell_name_from_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    if base.is_empty() {
        return None;
    }
    // Strip a trailing `.exe` so Windows shell paths still map.
    let stem = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    let shell = crate::completion::CompletionShell::parse(stem)?;
    let canonical = match shell {
        crate::completion::CompletionShell::Bash => "bash",
        crate::completion::CompletionShell::Zsh => "zsh",
        crate::completion::CompletionShell::Fish => "fish",
        crate::completion::CompletionShell::Powershell => "powershell",
        crate::completion::CompletionShell::Nushell => "nushell",
    };
    Some(canonical.to_string())
}

/// One-token positional hint for `bitty init <shell>` (issue #2367).
///
/// `bitty init fish` reads like a `shell-init` invocation. Exactly one
/// positional token that names a supported shell gets the targeted hint;
/// every other unexpected argument (unknown words, shell paths, extra
/// tokens) keeps the generic diagnostic unchanged. Returns `None` when the
/// generic path applies.
pub(crate) fn init_shell_name_hint(init_args: &[String]) -> Option<String> {
    let [token] = init_args else {
        return None;
    };
    let shell = crate::completion::CompletionShell::parse(token)?;
    let canonical = match shell {
        crate::completion::CompletionShell::Bash => "bash",
        crate::completion::CompletionShell::Zsh => "zsh",
        crate::completion::CompletionShell::Fish => "fish",
        crate::completion::CompletionShell::Powershell => "powershell",
        crate::completion::CompletionShell::Nushell => "nushell",
    };
    Some(format!(
        "bitty init: `{token}` is a shell name; did you mean `bitty shell-init {canonical}`?"
    ))
}

/// Detects the shell name for the handoff (CTX-1132, #1913): the wizard's
/// chosen shell wins, else `$SHELL`. Returns `None` when neither maps to a
/// supported `shell-init` shell (`cmd.exe` has no `CompletionShell`), so the
/// caller suppresses the hint instead of printing a wrong bash line. Never
/// reads the environment itself (pure over injected values, English-only).
pub(crate) fn init_detect_shell_for_handoff(
    chosen_shell: Option<&str>,
    shell_env: Option<&str>,
) -> Option<String> {
    if let Some(chosen) = chosen_shell {
        if let Some(name) = init_shell_name_from_path(chosen) {
            return Some(name);
        }
    }
    if let Some(env) = shell_env {
        if let Some(name) = init_shell_name_from_path(env) {
            return Some(name);
        }
    }
    None
}

/// Renders the exact shell-integration handoff line for a shell name
/// (CTX-1132, #1913; PRINT, never eval).
///
/// The line comes from [`crate::shell_init::install_line`], the same source
/// `bitty shell-init --help` prints, so the handoff and the documented
/// install command can never drift (issue #2372). Unknown names fall back to
/// bash, matching [`init_detect_shell_for_handoff`].
pub(crate) fn init_shell_init_line(shell: &str) -> String {
    let shell = crate::completion::CompletionShell::parse(shell.trim())
        .unwrap_or(crate::completion::CompletionShell::Bash);
    crate::shell_init::install_line(shell).to_string()
}

/// Second Nushell setup step (CTX-1132, #1913; CodeRabbit 4241676519).
///
/// Nushell parses `source` paths before `save -f` runs, so the save command
/// from [`init_shell_init_line`] alone leaves integration inactive. The
/// dispatch appends this hint for `nushell` only (other shells get `""`),
/// keeping their guidance unchanged. The text is shared with
/// `bitty shell-init --help` so both name the same follow-up.
pub(crate) fn init_shell_source_hint(shell: &str) -> &'static str {
    match crate::completion::CompletionShell::parse(shell.trim()) {
        Some(shell) => crate::shell_init::install_follow_up(shell),
        None => "",
    }
}

/// Declared native components for a bundled plugin id (CTX-1132, #1913).
///
/// Current bundled manifests declare no `[components]` section, so this
/// returns empty today (the component offer then prints a nothing-to-do
/// line). Kept as a function (not a constant) so a future manifest with a
/// `[components]` declaration flows into the offer without touching the
/// wizard: when that lands, return its component names here and the existing
/// offer installs the missing ones under the same opt-in gate.
pub(crate) fn init_bundled_plugin_components(id: &str) -> Vec<String> {
    let _ = id;
    Vec::new()
}

/// One-line PowerShell 7 advisory for the `bitty init` summary (bitty#3310).
///
/// Windows PowerShell 5.1 is what a fresh Windows host resolves when
/// PowerShell 7 is not installed yet. `configured` is the answer the profile
/// will carry (`None` means "use the platform chain") and `resolved` the host
/// probe, so the line fires for both an accepted default and an explicitly
/// chosen `powershell.exe`. Windows-only: other hosts have no `pwsh.exe` to
/// recommend.
pub(crate) fn init_powershell_upgrade_hint(
    configured: Option<&str>,
    resolved: Option<&str>,
) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let pinned = configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let program = pinned
        .as_deref()
        .or_else(|| resolved.map(str::trim).filter(|value| !value.is_empty()))?;
    let name = program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    if name != "powershell.exe" {
        return None;
    }
    // A pinned `terminal.shell` outranks the platform chain, so installing
    // PowerShell 7 alone would not switch it: that profile needs an edit.
    if pinned.is_some() {
        return Some(format!(
            "bitty init: terminal.shell pins Windows PowerShell 5.1 ({program}); install the \
             current PowerShell with `winget install --id Microsoft.PowerShell --source winget` \
             and point terminal.shell at pwsh.exe, or remove it to follow the platform chain"
        ));
    }
    Some(String::from(
        "bitty init: this host resolves Windows PowerShell 5.1; install the current PowerShell with \
         `winget install --id Microsoft.PowerShell --source winget` and Bitty prefers pwsh.exe on \
         the next start (no profile edit needed)",
    ))
}

/// Render the `bitty init` missing-extension hint.
///
/// Pinned form only: a bare `bitty extension install <name>` is a usage error
/// since bitty#2399, so the hint must never recommend it. `bitty init` itself
/// fetches nothing and does not resolve a latest release.
pub(crate) fn init_missing_component_hint(component: &str) -> String {
    format!(
        "bitty init: extension '{component}' is missing; re-run `bitty extension install {component} --version <X.Y.Z>` (exact pin; nothing fetched by init; latest selection is bitty-plugin-manager work)"
    )
}

/// Escapes a string for a double-quoted Lua value. Wizard inputs are
/// control-free by construction ([`init_clean_shell`]), generated values
/// harder still; backslash and quote are escaped so paths like
/// `C:\Tools\sh` stay one valid string.
pub(crate) fn init_lua_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(c),
        }
    }
    out
}

/// Appends one generated Lua line at `indent` spaces.
fn init_line(out: &mut String, indent: usize, text: &str) {
    out.push_str(&" ".repeat(indent));
    out.push_str(text);
    out.push('\n');
}

/// Indents a generated Lua snippet by `indent` spaces.
///
/// Snippets carry their own relative indentation (four spaces per nesting
/// level). With `commented`, `-- ` is inserted after the indent so a whole
/// example block can be uncommented verbatim; the commented form therefore
/// stays valid Lua and stays covered by the template tests.
fn init_block(code: &str, indent: usize, commented: bool) -> String {
    let mut out = String::with_capacity(code.len() + indent);
    for line in code.trim_end_matches('\n').lines() {
        out.push_str(&" ".repeat(indent));
        if commented {
            out.push_str("-- ");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

// Commented schema examples shared by the generated profile and the
// `config edit` starter. Every snippet is valid Lua when its leading `-- `
// is removed, so the examples cannot drift from the accepted schema.

const INIT_EXAMPLE_ANIMATIONS: &str = concat!(
    "animations = {\n",
    "    enabled = true, -- master switch\n",
    "    reduced_motion = \"auto\", -- never | always | auto\n",
    "    duration_ms = {\n",
    "        open = 150, close = 120, focus = 100, workspace = 200, -- 0..=500 ms\n",
    "        move = 150, resize = 120, drag = 150, -- 0..=500 ms\n",
    "    },\n",
    "    easing = {\n",
    "        open = \"ease_out\", close = \"ease_in\", focus = \"ease_in_out\",\n",
    "        workspace = \"ease_in_out\", move = \"ease_in_out\",\n",
    "        resize = \"ease_in_out\", drag = \"ease_out\", -- linear | ease_in | ease_out | ease_in_out | spring\n",
    "    },\n",
    "},\n",
);

const INIT_EXAMPLE_WINDOW: &str = concat!(
    "window = {\n",
    "    opacity = 1.0, -- 0.0..=1.0\n",
    "    padding = 8, -- 0..=64 logical px\n",
    "    radius_px = 0, -- 0..=24; parsed no-op today\n",
    "    blur_radius = 0, -- only 0 is accepted (OQ-038)\n",
    "},\n",
);

const INIT_EXAMPLE_LAYOUT: &str = concat!(
    "layout = {\n",
    "    gaps_in = 0, -- 0..=16 cells; 0 = edge-to-edge\n",
    "    gaps_out = 0, -- 0..=16 cells\n",
    "    resize_step = 0.05, -- 0.01..=0.20 split ratio per keypress\n",
    "},\n",
);

const INIT_EXAMPLE_SELECTION: &str = concat!(
    "selection = {\n",
    "    auto_copy = false, -- copy-on-select; Ctrl+Shift+C always copies\n",
    "},\n",
);

const INIT_EXAMPLE_MOUSE: &str = concat!(
    "mouse = {\n",
    "    focus_follows_mouse = true, -- false = click-to-focus\n",
    "    focus_follows_mouse_delay_ms = 0, -- 0..=2000 ms\n",
    "    right = \"none\", -- \"none\" or a keymap action\n",
    "    middle = \"paste_from_primary\", -- shipped default\n",
    "},\n",
);

const INIT_EXAMPLE_WORKSPACE: &str = concat!(
    "workspace = {\n",
    "    layout = \"dwindle\", -- default provider for new workspaces\n",
    "    show_bar = true, -- bar-plugin input\n",
    "    bar = {\n",
    "        edge = \"bottom\", -- top | bottom\n",
    "    },\n",
    "},\n",
);

const INIT_EXAMPLE_SCROLLBAR: &str = concat!(
    "scrollbar = {\n",
    "    mode = \"auto\", -- auto | always | hidden\n",
    "    width = 8, -- 1..=32 logical px\n",
    "},\n",
);

const INIT_EXAMPLE_VIEWS: &str = concat!(
    "views = {\n",
    "    [\"*\"] = { border_color_focused = \"#33CCFF\" },\n",
    "    [\"ws:2\"] = { border_width_idle = 1 },\n",
    "},\n",
);

const INIT_EXAMPLE_INPUT: &str = concat!(
    "input = {\n",
    "    leader = \"ctrl+b\", -- default: alt+space (ctrl+space on Windows)\n",
    "    timeout_len = 1000, -- 100..=60000 ms\n",
    "},\n",
);

const INIT_EXAMPLE_FONT_OPTIONAL: &str = concat!(
    "line_height = 1.375, -- 1.0..=2.0\n",
    "letter_spacing = 2.0, -- 0.0..=8.0 px\n",
    "disable_ligatures = \"never\", -- never | cursor | always\n",
    "fallback = { \"Noto Sans Symbols 2\" }, -- up to 8 families\n",
    "features = { \"calt\", \"ss01\" }, -- up to 32 OpenType tags\n",
);

const INIT_EXAMPLE_DECORATION_OPTIONAL: &str = concat!(
    "content_inset = 6, -- 0..=32 px\n",
    "border_color_focused = \"#33CCFF\", -- #RRGGBB or #RRGGBBAA\n",
    "border_color_idle = \"#595959AA\", -- #RRGGBB or #RRGGBBAA\n",
    "border_width_focused = 2, -- 0..=16 px\n",
    "border_width_idle = 1, -- 0..=16 px\n",
);

const INIT_EXAMPLE_TERMINAL_OPTIONAL: &str = concat!(
    "scroll_lines_per_notch = 3, -- 1..=32\n",
    "scroll_pixels_per_notch = 16, -- 1..=256\n",
    "page_scroll_percent = 75, -- 10..=100\n",
    "cursor_style = \"default\", -- default | blinking_block | steady_block | blinking_underline | steady_underline | blinking_bar | steady_bar\n",
    "bell = \"visual\", -- off | visual | audible | both\n",
);

const INIT_EXAMPLE_KEYMAPS: &str = concat!(
    "keymaps = {\n",
    "    { chord = \"ctrl+shift+p\", action = \"toggle_palette\", context = \"global\" },\n",
    "},\n",
);

/// Commented font defaults for the generated profile and the `config edit`
/// starter.
///
/// The family is the shipped platform default (issue #2931), not a pinned
/// Linux face: a macOS/Windows profile that documented `JetBrainsMono Nerd
/// Font` would point at a family the host does not ship, and an explicit
/// family bypasses the platform preference resolution.
fn init_font_defaults() -> String {
    format!(
        concat!(
            "font = {{\n",
            "    family = \"{}\",\n",
            "    size = 12,\n",
            "    line_height = 1.375,\n",
            "    letter_spacing = 2.0,\n",
            "    disable_ligatures = \"never\",\n",
            "}},\n",
        ),
        bitty_config::types::DEFAULT_FONT_FAMILY
    )
}

const INIT_DECORATION_DEFAULTS: &str = concat!(
    "decoration = {\n",
    "    gaps_in = 6,\n",
    "    gaps_out = 6,\n",
    "    border = 1,\n",
    "    radius = 6,\n",
    "    content_inset = 6,\n",
    "},\n",
);

const INIT_TERMINAL_DEFAULTS: &str = concat!(
    "terminal = {\n",
    "    scrollback = 10000,\n",
    "    scroll_lines_per_notch = 3,\n",
    "    scroll_pixels_per_notch = 16,\n",
    "    page_scroll_percent = 75,\n",
    "    cursor_style = \"default\",\n",
    "    bell = \"visual\",\n",
    "},\n",
);

/// Appearance section shared by the profile and starter templates.
///
/// The manual (`bitty-manual/en/configuration/themes.md`) documents exactly
/// this nested shape; the flat top-level `theme` alias stays accepted for
/// compatibility but is never generated.
pub(crate) fn init_render_appearance_section(theme: &str) -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Appearance: a built-in theme preset (`bitty list themes` prints the",
    );
    init_line(
        &mut out,
        4,
        "-- catalog) or a local theme file (`local:<name>`). Unknown names fail closed.",
    );
    init_line(&mut out, 4, "appearance = {");
    init_line(
        &mut out,
        8,
        &format!("theme = \"{}\",", init_lua_escape(theme)),
    );
    init_line(
        &mut out,
        8,
        "-- Panel animations use the RFC-0002 defaults (durations 0..=500 ms).",
    );
    out.push_str(&init_block(INIT_EXAMPLE_ANIMATIONS, 8, true));
    init_line(&mut out, 4, "},");
    out
}

/// Font section for the generated profile: the wizard answers plus the
/// optional schema leaves as commented examples.
fn init_render_font_section(answers: &InitAnswers) -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Font: `family` and `size` are required together; size is in points",
    );
    init_line(
        &mut out,
        4,
        "-- (0 < size <= 128). Optional keys default to the shipped values.",
    );
    init_line(&mut out, 4, "font = {");
    init_line(
        &mut out,
        8,
        &format!("family = \"{}\",", init_lua_escape(&answers.font_family)),
    );
    init_line(&mut out, 8, &format!("size = {},", answers.font_size));
    out.push_str(&init_block(INIT_EXAMPLE_FONT_OPTIONAL, 8, true));
    init_line(&mut out, 4, "},");
    out
}

/// Decoration section for the generated profile.
fn init_render_decoration_section(answers: &InitAnswers) -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Decoration: Core-owned view frames in logical px. Defaults are gaps",
    );
    init_line(
        &mut out,
        4,
        "-- 6/6, border 1, radius 6, content inset 6; safe mode uses 0/0/1/0/0.",
    );
    init_line(
        &mut out,
        4,
        "-- Bounds: gaps/content_inset 0..=32, border 0..=8, radius 0..=16.",
    );
    init_line(&mut out, 4, "decoration = {");
    init_line(&mut out, 8, &format!("gaps_in = {},", answers.gaps_in));
    init_line(&mut out, 8, &format!("gaps_out = {},", answers.gaps_out));
    init_line(&mut out, 8, &format!("border = {},", answers.border));
    init_line(&mut out, 8, &format!("radius = {},", answers.radius));
    out.push_str(&init_block(INIT_EXAMPLE_DECORATION_OPTIONAL, 8, true));
    init_line(&mut out, 4, "},");
    out
}

/// Terminal section for the generated profile.
fn init_render_terminal_section(answers: &InitAnswers) -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Terminal: scrollback 0..=100000 lines (default 10000) and an optional",
    );
    init_line(
        &mut out,
        4,
        "-- shell argv[0] (omit for $SHELL or /bin/sh). Wheel/page scroll, cursor",
    );
    init_line(&mut out, 4, "-- shape, and bell are restart-required.");
    init_line(&mut out, 4, "terminal = {");
    init_line(
        &mut out,
        8,
        &format!("scrollback = {},", answers.scrollback),
    );
    if let Some(shell) = &answers.shell {
        init_line(
            &mut out,
            8,
            &format!("shell = \"{}\",", init_lua_escape(shell)),
        );
    } else {
        out.push_str(&init_block("shell = \"/bin/fish\",\n", 8, true));
    }
    out.push_str(&init_block(INIT_EXAMPLE_TERMINAL_OPTIONAL, 8, true));
    init_line(&mut out, 4, "},");
    out
}

/// Renders the one-click vim preset block FROM the shipped defaults
/// ([`bitty_config::keymap::DEFAULT_KEYMAPS`], CTX-0178) so the preset and
/// the binary defaults cannot drift: any future default change flows into
/// the wizard output automatically, and
/// `init_vim_preset_agrees_with_shipped_defaults` pins the agreement.
pub(crate) fn init_render_vim_keymaps() -> String {
    let mut out = String::new();
    init_line(&mut out, 4, "keymaps = {");
    for (chord, action) in bitty_config::keymap::DEFAULT_KEYMAPS {
        init_line(
            &mut out,
            8,
            &format!("{{ chord = \"{chord}\", action = \"{action}\", context = \"global\" }},"),
        );
    }
    init_line(&mut out, 4, "},");
    out
}

/// Commented `window` example shared by both templates.
pub(crate) fn init_documented_window() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Window: whole-window opacity 0.0..=1.0 (default 1.0) and padding",
    );
    init_line(
        &mut out,
        4,
        "-- 0..=64 logical px (default 8). radius_px 0..=24 is parsed but is a",
    );
    init_line(
        &mut out,
        4,
        "-- no-op today; blur_radius accepts only 0 until OQ-038 lands.",
    );
    init_line(
        &mut out,
        4,
        "-- Background images use window.background_image, background_fit",
    );
    init_line(
        &mut out,
        4,
        "-- (fill | fit | center | tile | stretch), background_opacity 0.0..=1.0,",
    );
    init_line(
        &mut out,
        4,
        "-- and background_position; roots come from decoration.background_image_roots.",
    );
    out.push_str(&init_block(INIT_EXAMPLE_WINDOW, 4, true));
    out
}

/// Commented `layout` example shared by both templates.
pub(crate) fn init_documented_layout() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Layout: tiled pane gaps in character cells (0 = edge-to-edge; both",
    );
    init_line(
        &mut out,
        4,
        "-- default 0) and the split-ratio delta per resize keypress.",
    );
    out.push_str(&init_block(INIT_EXAMPLE_LAYOUT, 4, true));
    out
}

/// Commented `selection` example shared by both templates.
pub(crate) fn init_documented_selection() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Selection: copy-on-select is off by default (kitty/ghostty parity);",
    );
    init_line(
        &mut out,
        4,
        "-- Ctrl+Shift+C always copies the committed selection.",
    );
    out.push_str(&init_block(INIT_EXAMPLE_SELECTION, 4, true));
    out
}

/// Commented `mouse` example shared by both templates.
pub(crate) fn init_documented_mouse() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Mouse: hover focus is on by default; false preserves click-to-focus.",
    );
    init_line(
        &mut out,
        4,
        "-- Buttons take \"none\" or any keymap action; panes that capture mouse",
    );
    init_line(
        &mut out,
        4,
        "-- reporting always receive protocol bytes instead of a host action.",
    );
    out.push_str(&init_block(INIT_EXAMPLE_MOUSE, 4, true));
    out
}

/// Commented `workspace` example shared by both templates.
pub(crate) fn init_documented_workspace() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Workspace: `layout` names the default tiled provider for new",
    );
    init_line(
        &mut out,
        4,
        "-- workspaces (omit to preserve the current tree). show_bar and bar.edge",
    );
    init_line(
        &mut out,
        4,
        "-- are reserved Core inputs consumed by the bar plugin.",
    );
    out.push_str(&init_block(INIT_EXAMPLE_WORKSPACE, 4, true));
    out
}

/// Commented `scrollbar` example shared by both templates.
pub(crate) fn init_documented_scrollbar() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Scrollbar: auto reveals the overlay on hover; always pins it visible;",
    );
    init_line(
        &mut out,
        4,
        "-- hidden disables it. Width is 1..=32 logical px.",
    );
    out.push_str(&init_block(INIT_EXAMPLE_SCROLLBAR, 4, true));
    out
}

/// Commented `views` example shared by both templates.
pub(crate) fn init_documented_views() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Views: per-view appearance overrides. Selectors are \"*\"; a content",
    );
    init_line(
        &mut out,
        4,
        "-- type (empty | terminal | rich | browser); \"ws:1\"..\"ws:16\"; or",
    );
    init_line(
        &mut out,
        4,
        "-- \"view:<id>\". Tiers apply * < content < ws < view, per field.",
    );
    init_line(
        &mut out,
        4,
        "-- Accepted fields are the outline colors/widths, background image/fit,",
    );
    init_line(
        &mut out,
        4,
        "-- glow color/width, and background tint/strength.",
    );
    out.push_str(&init_block(INIT_EXAMPLE_VIEWS, 4, true));
    out
}

/// Commented `input` example shared by both templates.
pub(crate) fn init_documented_input() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Input: Leader chord and pending-window timeout. The top-level",
    );
    init_line(
        &mut out,
        4,
        "-- leader_key/leader_timeout_ms aliases stay accepted for compatibility.",
    );
    out.push_str(&init_block(INIT_EXAMPLE_INPUT, 4, true));
    out
}

/// Commented `close_confirm` example shared by both templates.
pub(crate) fn init_documented_close_confirm() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Close safety: always | when_busy (default) | never.",
    );
    init_line(&mut out, 4, "-- close_confirm = \"when_busy\",");
    out
}

/// Commented keymap summary and example shared by the profile default and
/// starter.
pub(crate) fn init_documented_keymaps() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Chrome keys: the shipped Alt-as-Mod defaults apply (Alt+h/j/k/l or",
    );
    init_line(
        &mut out,
        4,
        "-- Alt+arrows move focus, Alt+1..9 jump to workspace N, Alt+u/i page,",
    );
    init_line(
        &mut out,
        4,
        "-- Shift+Alt+h/j/k/l split, Shift+Ctrl+h/j/k/l resize, Alt+w close,",
    );
    init_line(
        &mut out,
        4,
        "-- Alt+z/m/f zoom, Ctrl+Tab cycle, Ctrl+Shift+C/V copy/paste). Set",
    );
    init_line(
        &mut out,
        4,
        "-- mod_key = \"super\" at top level to flip the shipped map.",
    );
    init_line(
        &mut out,
        4,
        "-- Keymaps: context + chord identifies a binding, so an entry replaces",
    );
    init_line(
        &mut out,
        4,
        "-- the shipped binding with the same identity. For example (the palette",
    );
    init_line(&mut out, 4, "-- action requires the palette plugin):");
    out.push_str(&init_block(INIT_EXAMPLE_KEYMAPS, 4, true));
    out
}

/// Commented full font defaults for the `config edit` starter.
pub(crate) fn init_documented_font_defaults() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Font: `family` and `size` are required together; size is in points",
    );
    init_line(
        &mut out,
        4,
        "-- (0 < size <= 128). Optional keys carry their shipped defaults.",
    );
    out.push_str(&init_block(&init_font_defaults(), 4, true));
    out
}

/// Commented full decoration defaults for the `config edit` starter.
pub(crate) fn init_documented_decoration_defaults() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Decoration: Core-owned view frames in logical px (defaults shown);",
    );
    init_line(
        &mut out,
        4,
        "-- safe mode forces gaps/radius/inset 0 and border 1.",
    );
    out.push_str(&init_block(INIT_DECORATION_DEFAULTS, 4, true));
    out
}

/// Commented full terminal defaults for the `config edit` starter.
pub(crate) fn init_documented_terminal_defaults() -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        4,
        "-- Terminal: scrollback and wheel/page-scroll defaults shown; `shell`",
    );
    init_line(
        &mut out,
        4,
        "-- is omitted so startup uses $SHELL or /bin/sh. cursor_style and bell",
    );
    init_line(&mut out, 4, "-- are restart-required.");
    out.push_str(&init_block(INIT_TERMINAL_DEFAULTS, 4, true));
    out
}

/// Renders wizard answers as an `init.lua` return table. The output always
/// parses via `bitty-config::file::parse_lua_config` (pinned by
/// `init_rendered_config_parses_and_merges_to_effective`): the nested
/// `appearance.theme`, `font` pair, and the `decoration`/`terminal`/
/// `close_confirm` basics are always present with shipped keys only, and the
/// `keymaps` section appears only for the vim preset.
pub(crate) fn render_init_lua(answers: &InitAnswers) -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        0,
        "-- bitty profile defaults (Lua, wezterm-style), written by `bitty init`.",
    );
    init_line(
        &mut out,
        0,
        "-- This file is a profile, not the active selector; override values in",
    );
    init_line(
        &mut out,
        0,
        "-- init.lua or extend this profile from another named profile.",
    );
    init_line(
        &mut out,
        0,
        "-- Evaluated in the bitty-lua sandbox (same budgets as plugins; no io/os).",
    );
    init_line(
        &mut out,
        0,
        "-- Unknown keys fail closed; validate with `bitty config check`.",
    );
    init_line(
        &mut out,
        0,
        "-- Commented lines and blocks are schema examples: uncomment what you need;",
    );
    init_line(
        &mut out,
        0,
        "-- every uncommented value is a shipped default or a wizard answer.",
    );
    init_line(&mut out, 0, "return {");
    out.push_str(&init_render_appearance_section(&answers.theme));
    out.push_str(&init_render_font_section(answers));
    out.push_str(&init_documented_window());
    out.push_str(&init_documented_layout());
    out.push_str(&init_render_decoration_section(answers));
    out.push_str(&init_render_terminal_section(answers));
    out.push_str(&init_documented_selection());
    out.push_str(&init_documented_mouse());
    out.push_str(&init_documented_workspace());
    out.push_str(&init_documented_scrollbar());
    out.push_str(&init_documented_views());
    out.push_str(&init_documented_input());
    init_line(
        &mut out,
        4,
        "-- Close safety: always | when_busy (default) | never.",
    );
    init_line(
        &mut out,
        4,
        &format!("close_confirm = \"{}\",", answers.close_confirm.as_str()),
    );
    match answers.key_preset {
        InitKeyPreset::Default => {
            out.push_str(&init_documented_keymaps());
        }
        InitKeyPreset::Vim => {
            init_line(
                &mut out,
                4,
                "-- Chrome keys: one-click vim preset (Alt+h/j/k/l move, Alt+1..9",
            );
            init_line(
                &mut out,
                4,
                "-- jump, Alt+u/i page, Shift+Alt+h/j/k/l split, Alt+w close, Alt+z",
            );
            init_line(
                &mut out,
                4,
                "-- zoom). This is the map the binary ships; entries here replace",
            );
            init_line(
                &mut out,
                4,
                "-- defaults by context + chord identity, so tweak freely.",
            );
            out.push_str(&init_render_vim_keymaps());
        }
    }
    init_line(&mut out, 0, "}");
    out
}

/// Renders the `minimal` preset: the smallest seeded profile is one nested
/// `appearance.theme`, and value blocks appear only for flags the caller
/// explicitly set.
///
/// The output always parses via `bitty-config::file::parse_lua_config`; it
/// never invents keys and never writes font/decoration/terminal/close_confirm
/// blocks the user did not ask for. `answers` already carries the applied
/// overrides, so the emitted values match `--help` and the recap.
pub(crate) fn render_minimal_profile_lua(
    answers: &InitAnswers,
    overrides: &InitOverrides,
) -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        0,
        "-- bitty minimal profile, written by `bitty init --profile minimal`.",
    );
    init_line(
        &mut out,
        0,
        "-- Everything not listed here uses the shipped defaults; add overrides",
    );
    init_line(
        &mut out,
        0,
        "-- freely. Evaluated in the bitty-lua sandbox (same budgets as plugins;",
    );
    init_line(
        &mut out,
        0,
        "-- no io/os). Unknown keys fail closed; validate with `bitty config check`.",
    );
    init_line(
        &mut out,
        0,
        "-- A larger, fully commented reference is written by `bitty init`.",
    );
    init_line(&mut out, 0, "return {");
    init_line(&mut out, 4, "appearance = {");
    init_line(
        &mut out,
        8,
        &format!("theme = \"{}\",", init_lua_escape(&answers.theme)),
    );
    init_line(&mut out, 4, "},");
    if overrides.font_family.is_some() || overrides.font_size.is_some() {
        init_line(&mut out, 4, "font = {");
        init_line(
            &mut out,
            8,
            &format!("family = \"{}\",", init_lua_escape(&answers.font_family)),
        );
        init_line(&mut out, 8, &format!("size = {},", answers.font_size));
        init_line(&mut out, 4, "},");
    }
    if overrides.gaps_in.is_some()
        || overrides.gaps_out.is_some()
        || overrides.border.is_some()
        || overrides.radius.is_some()
    {
        init_line(&mut out, 4, "decoration = {");
        init_line(&mut out, 8, &format!("gaps_in = {},", answers.gaps_in));
        init_line(&mut out, 8, &format!("gaps_out = {},", answers.gaps_out));
        init_line(&mut out, 8, &format!("border = {},", answers.border));
        init_line(&mut out, 8, &format!("radius = {},", answers.radius));
        init_line(&mut out, 4, "},");
    }
    if overrides.scrollback.is_some() {
        init_line(&mut out, 4, "terminal = {");
        init_line(
            &mut out,
            8,
            &format!("scrollback = {},", answers.scrollback),
        );
        init_line(&mut out, 4, "},");
    }
    if overrides.close_confirm.is_some() {
        init_line(
            &mut out,
            4,
            &format!("close_confirm = \"{}\",", answers.close_confirm.as_str()),
        );
    }
    init_line(&mut out, 0, "}");
    out
}

/// Renders the thin User-layer selector (`init.lua`) for a profile
/// (CTX-1404 / issue #2187).
///
/// The versioned `format` discriminator is the only marker that makes the
/// file a selector; an unmarked file keeps the legacy plain-configuration
/// path. User overrides belong beside the selector keys in this same return
/// table and win over the selected profile (`file > profile`).
pub(crate) fn render_selector_lua(profile: &str) -> String {
    let mut out = String::new();
    init_line(
        &mut out,
        0,
        "-- bitty user configuration selector, written by `bitty init`.",
    );
    init_line(
        &mut out,
        0,
        "-- The selected profile holds the generated defaults; add your overrides",
    );
    init_line(
        &mut out,
        0,
        "-- in this table. For example, uncomment the window line inside it.",
    );
    init_line(
        &mut out,
        0,
        "-- Switch profiles explicitly with `bitty config profile use NAME`.",
    );
    init_line(
        &mut out,
        0,
        "-- Evaluated in the bitty-lua sandbox (same budgets as plugins; no io/os).",
    );
    init_line(
        &mut out,
        0,
        "-- Unknown keys fail closed; validate with `bitty config check`.",
    );
    init_line(&mut out, 0, "return {");
    init_line(
        &mut out,
        4,
        &format!(
            "format = \"{}\",",
            bitty_config::file::PROFILE_SELECTOR_FORMAT
        ),
    );
    init_line(
        &mut out,
        4,
        &format!("profile = \"{}\",", init_lua_escape(profile)),
    );
    init_line(&mut out, 4, "-- overrides go here");
    init_line(&mut out, 4, "-- window = { opacity = 0.95, padding = 8 },");
    init_line(&mut out, 0, "}");
    out
}

/// Wizard line-editing escape outcome: one parsed `ESC`-led sequence mapped
/// to an editing action. The tables mirror the terminal input encoder
/// (`bitty-platform::keyboard`: `encode_named_key` legacy sequences plus
/// the kitty `ext_functional_key` codes framed by
/// `encode_key_event_kitty_protocol`) so every byte pattern the terminal
/// can emit for the listed keys decodes here instead of landing in answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitEscapeAction {
    /// Cursor one cell left.
    Left,
    /// Cursor one cell right.
    Right,
    /// Recall older history entry.
    Up,
    /// Recall newer history entry (or restore the saved buffer).
    Down,
    /// Cursor to the start of the buffer.
    Home,
    /// Cursor to the end of the buffer.
    End,
    /// Delete the cell under the cursor (DEL / `CSI 3 ~` / kitty `3 u`).
    DeleteAt,
    /// Delete the cell before the cursor (kitty `127 u`).
    Backspace,
    /// Insert one space (kitty `32 u`).
    InsertSpace,
    /// kitty `13 u` (Enter): submit the buffer immediately.
    Submit,
    /// Consumed bytes carry no editing meaning (INS, F-keys, PageUp/Down,
    /// unknown CSI/SS3/OSC, bare ESC, Alt prefix): drop, never insert.
    Ignore,
}

/// Parses one `ESC`-led sequence at `raw[pos]` (`raw[pos] == 0x1b`).
/// Returns the editing action plus the number of bytes consumed.
/// Never fails: truncated or unknown sequences consume through the line end
/// (or their terminator) as [`InitEscapeAction::Ignore`] so raw `ESC` bytes
/// can never leak into an answer.
fn init_parse_escape_at(raw: &[u8], pos: usize) -> (InitEscapeAction, usize) {
    use InitEscapeAction as A;
    let len = raw.len();
    if pos + 1 >= len {
        return (A::Ignore, 1);
    }
    let second = raw[pos + 1];
    // CSI: `ESC [ ... final(0x40..=0x7e)`.
    if second == b'[' {
        let mut end = pos + 2;
        while end < len && !(0x40..=0x7e).contains(&raw[end]) {
            // Bound the scan so a pasted megabyte without a final byte
            // cannot grow the parse: past 32 parameter bytes the rest of
            // the line is one ignored sequence.
            if end - (pos + 2) >= 32 {
                return (A::Ignore, len - pos);
            }
            end += 1;
        }
        if end >= len {
            return (A::Ignore, len - pos);
        }
        let final_byte = raw[end];
        let consumed = end - pos + 1;
        match final_byte {
            b'A' => return (A::Up, consumed),
            b'B' => return (A::Down, consumed),
            b'C' => return (A::Right, consumed),
            b'D' => return (A::Left, consumed),
            b'H' => return (A::Home, consumed),
            b'F' => return (A::End, consumed),
            b'P' | b'Q' | b'S' => return (A::Ignore, consumed),
            b'~' => {
                // `CSI <n> [;...] ~`: first number selects the key.
                // `1`/`7` Home, `4`/`8` End, `2` INS (ignore), `3` DEL,
                // `5`/`6` PageUp/PageDown (ignore), `11`/`12` F1/F2
                // (ignore); anything else (including bracketed-paste
                // `200`/`201`) is ignored.
                let params = &raw[pos + 2..end];
                let mut first: u32 = 0;
                let mut has_digit = false;
                for &b in params {
                    if b.is_ascii_digit() {
                        has_digit = true;
                        first = first.saturating_mul(10).saturating_add(u32::from(b - b'0'));
                    } else {
                        break;
                    }
                }
                if !has_digit {
                    return (A::Ignore, consumed);
                }
                match first {
                    1 | 7 => return (A::Home, consumed),
                    4 | 8 => return (A::End, consumed),
                    3 => return (A::DeleteAt, consumed),
                    _ => return (A::Ignore, consumed),
                }
            }
            b'u' => {
                // Kitty `CSI <code> [;...] u`: first code selects the key
                // (`ext_functional_key` + `encode_key_event_kitty_protocol`
                // framing: `27` ESC, `13` Enter, `9` Tab, `127`
                // Backspace, `32` Space, `2` INS, `3` DEL, `11`/`12`
                // F1/F2; arrows use trailers `A`/`B`/`C`/`D` above).
                let params = &raw[pos + 2..end];
                let mut first: u32 = 0;
                let mut has_digit = false;
                for &b in params {
                    if b.is_ascii_digit() {
                        has_digit = true;
                        first = first.saturating_mul(10).saturating_add(u32::from(b - b'0'));
                    } else {
                        break;
                    }
                }
                if !has_digit {
                    return (A::Ignore, consumed);
                }
                match first {
                    13 => return (A::Submit, consumed),
                    127 => return (A::Backspace, consumed),
                    32 => return (A::InsertSpace, consumed),
                    3 => return (A::DeleteAt, consumed),
                    _ => return (A::Ignore, consumed),
                }
            }
            _ => return (A::Ignore, consumed),
        }
    }
    // SS3: `ESC O <letter>` (application cursor + F1-F4 legacy).
    if second == b'O' {
        if pos + 2 >= len {
            // Bare `ESC O` at the end of the line is Alt+O, not SS3:
            // drop only the `ESC` and let `O` insert normally.
            return (A::Ignore, 1);
        }
        match raw[pos + 2] {
            b'A' => return (A::Up, 3),
            b'B' => return (A::Down, 3),
            b'C' => return (A::Right, 3),
            b'D' => return (A::Left, 3),
            b'H' => return (A::Home, 3),
            b'F' => return (A::End, 3),
            b'P' | b'Q' | b'R' | b'S' => return (A::Ignore, 3),
            _ => return (A::Ignore, 1),
        }
    }
    // OSC / DCS / SOS / PM / APC introductions (`ESC ] P X ^ _`):
    // consume through `BEL` or `ESC \` so a pasted OSC never leaks its
    // payload into the answer.
    if matches!(second, b']' | b'P' | b'X' | b'^' | b'_') {
        let mut i = pos + 2;
        while i < len {
            if raw[i] == 0x07 {
                return (A::Ignore, i - pos + 1);
            }
            if raw[i] == 0x1b && i + 1 < len && raw[i + 1] == b'\\' {
                return (A::Ignore, i - pos + 2);
            }
            // Bound the scan: past 4 KiB the rest of the line is one
            // ignored sequence.
            if i - (pos + 2) >= INIT_MAX_LINE_BYTES {
                return (A::Ignore, len - pos);
            }
            i += 1;
        }
        return (A::Ignore, len - pos);
    }
    // Charset / single-shift introductions (`ESC (`, `ESC )`, `ESC #`, ...):
    // three-byte ignored sequences, never Alt prefixes.
    if matches!(second, b'(' | b')' | b'#' | b'%') {
        let take = (len - pos).min(3);
        return (A::Ignore, take);
    }
    // Anything else (`ESC` + printable) is an Alt prefix
    // (`metaSendsEscape`): drop only the `ESC` so the following character
    // inserts without its modifier. Non-printable followers drop the `ESC`
    // too; the follower itself is handled (dropped) next iteration.
    (A::Ignore, 1)
}

/// Decodes one raw wizard line (without the trailing newline) through the
/// terminal key tables into the final answer.
///
/// Editing model (headless-pure over the injected bytes, so piped-stdin
/// tests drive it byte-identically to a canonical-mode TTY whose kernel
/// delivered the same `ESC [` bytes for the listed keys):
///
/// - Printable ASCII and valid UTF-8 insert at the cursor.
/// - `BS`/`DEL` (`0x08`/`0x7f`) delete before the cursor; `CSI 3 ~` (and
///   kitty `3 u`) delete under the cursor.
/// - Arrows move (`CSI A`/`B`/`C`/`D` with any modifiers, application
///   `SS3` variants, kitty `CSI u` arrow trailers included); `Left`/`Right`
///   at the edges stay.
/// - `Home` (`CSI H`, `SS3 H`, `CSI 1 ~`/`7 ~`) and `End` (`CSI F`,
///   `SS3 F`, `CSI 4 ~`/`8 ~`) jump.
/// - `Up`/`Down` walk `history` (previous successful wizard answers in this
///   run) with the current buffer saved across the walk; empty history or
///   the walk ends stay gracefully.
/// - `INS` (`CSI 2 ~`), `F1`/`F2` (`SS3 P`/`Q`, `CSI 11 ~`/`12 ~`, kitty
///   `P`/`Q` trailers), PageUp/PageDown, bare `ESC`, unknown CSI/SS3/OSC,
///   Alt prefixes, and every other control byte are ignored.
///
/// Total: raw `ESC` (`0x1b`) is never inserted, so `^[[A`-style text can
/// never land in an answer. The result is truncated to
/// [`INIT_MAX_LINE_BYTES`] on a character boundary.
pub(crate) fn init_decode_line_bytes(raw: &[u8], history: &[String]) -> String {
    let mut buffer: Vec<char> = Vec::new();
    let mut cursor: usize = 0;
    let mut history_index: Option<usize> = None;
    let mut saved: Vec<char> = Vec::new();
    let mut i = 0;
    let len = raw.len();
    while i < len {
        let byte = raw[i];
        if byte == 0x1b {
            let (action, consumed) = init_parse_escape_at(raw, i);
            match action {
                InitEscapeAction::Left => {
                    cursor = cursor.saturating_sub(1);
                }
                InitEscapeAction::Right => {
                    cursor = cursor.saturating_add(1).min(buffer.len());
                }
                InitEscapeAction::Up => {
                    if !history.is_empty() {
                        match history_index {
                            None => {
                                saved = buffer.clone();
                                let index = history.len() - 1;
                                buffer = history[index].chars().collect();
                                cursor = buffer.len();
                                history_index = Some(index);
                            }
                            Some(0) => {}
                            Some(index) => {
                                let next = index - 1;
                                buffer = history[next].chars().collect();
                                cursor = buffer.len();
                                history_index = Some(next);
                            }
                        }
                    }
                }
                InitEscapeAction::Down => match history_index {
                    None => {}
                    Some(index) if index + 1 >= history.len() => {
                        buffer = saved.clone();
                        cursor = buffer.len();
                        history_index = None;
                    }
                    Some(index) => {
                        let next = index + 1;
                        buffer = history[next].chars().collect();
                        cursor = buffer.len();
                        history_index = Some(next);
                    }
                },
                InitEscapeAction::Home => cursor = 0,
                InitEscapeAction::End => cursor = buffer.len(),
                InitEscapeAction::DeleteAt => {
                    if cursor < buffer.len() {
                        buffer.remove(cursor);
                    }
                }
                InitEscapeAction::Backspace => {
                    if cursor > 0 {
                        cursor = cursor.saturating_sub(1);
                        buffer.remove(cursor);
                    }
                }
                InitEscapeAction::InsertSpace => {
                    buffer.insert(cursor, ' ');
                    cursor += 1;
                }
                InitEscapeAction::Submit => break,
                InitEscapeAction::Ignore => {}
            }
            i += consumed.max(1);
            continue;
        }
        if byte == 0x7f || byte == 0x08 {
            if cursor > 0 {
                cursor = cursor.saturating_sub(1);
                buffer.remove(cursor);
            }
            i += 1;
            continue;
        }
        if byte < 0x20 {
            // Remaining C0 controls (`\r`, `\t`, `Ctrl+letter` bytes,
            // `BEL`, ...) carry no answer text: drop so they can never
            // land in an answer (validators reprompt on nothing, not on
            // garbage).
            i += 1;
            continue;
        }
        if byte < 0x80 {
            buffer.insert(cursor, byte as char);
            cursor += 1;
            i += 1;
            continue;
        }
        // Multi-byte UTF-8: decode one character from the leading byte.
        let width = if byte >= 0xf0 {
            4
        } else if byte >= 0xe0 {
            3
        } else if byte >= 0xc0 {
            2
        } else {
            // Stray continuation byte: drop.
            i += 1;
            continue;
        };
        if i + width > len {
            break;
        }
        match std::str::from_utf8(&raw[i..i + width]) {
            Ok(text) => {
                if let Some(ch) = text.chars().next() {
                    buffer.insert(cursor, ch);
                    cursor += 1;
                }
                i += width;
            }
            Err(_) => {
                i += 1;
            }
        }
    }
    let mut out: String = buffer.into_iter().collect();
    if out.len() > INIT_MAX_LINE_BYTES {
        let mut boundary = INIT_MAX_LINE_BYTES;
        while boundary > 0 && !out.is_char_boundary(boundary) {
            boundary -= 1;
        }
        out.truncate(boundary);
    }
    out
}

/// Reads one stdin line without the trailing newline. `None` on EOF or I/O
/// error (the wizard aborts rather than guessing). Overlong lines are
/// truncated to [`INIT_MAX_LINE_BYTES`] so a pasted megabyte cannot grow
/// the answer buffer.
///
/// Key-aware: the raw bytes (including the `ESC [` sequences a
/// canonical-mode TTY delivers for arrows/DEL/INS/HOME/END/F-keys) run
/// through [`init_decode_line_bytes`] with an empty history, so raw `ESC`
/// bytes never land in the returned answer.
#[allow(dead_code)]
pub(crate) fn init_read_line(input: &mut dyn std::io::BufRead) -> Option<String> {
    init_read_line_with_history(input, &[]).map(|(_, line)| line)
}

/// Whether the decoded answer must be redrawn to `output` so the display
/// matches the submitted value.
///
/// On a canonical-mode TTY the kernel echoes the raw typed bytes before this
/// code ever runs: arrow/history/erase escape sequences (`ESC [ D`, ...),
/// dropped control bytes, and silently truncated tails all stay on screen
/// while [`init_decode_line_bytes`] submits something else. Byte-inequality
/// between the cooked line and the decoded answer is exactly that case, so
/// a redraw is needed; identical bytes mean the kernel echo already shows
/// the submitted value and nothing is printed.
pub(crate) fn init_line_needs_redraw(raw: &[u8], decoded: &str) -> bool {
    raw != decoded.as_bytes()
}

/// [`init_read_line`] with `Up`/`Down` history recall over the previous
/// successful wizard answers in this run; empty history stays gracefully.
/// History itself is only appended by [`init_ask`] on successful parses —
/// reading never mutates it.
///
/// Returns the cooked stdin bytes alongside the decoded answer so the caller
/// can redraw the display when decoding changed what the kernel echoed (see
/// [`init_line_needs_redraw`]).
pub(crate) fn init_read_line_with_history(
    input: &mut dyn std::io::BufRead,
    history: &[String],
) -> Option<(Vec<u8>, String)> {
    let mut raw: Vec<u8> = Vec::new();
    match input.read_until(b'\n', &mut raw) {
        Ok(0) => None,
        Ok(_) => {
            if raw.ends_with(b"\n") {
                raw.pop();
            }
            if raw.ends_with(b"\r") {
                raw.pop();
            }
            // Bound the raw scan: escape overhead past the answer cap is
            // dropped before decoding (the decoded answer is capped again
            // in `init_decode_line_bytes`).
            if raw.len() > INIT_MAX_LINE_BYTES + 256 {
                raw.truncate(INIT_MAX_LINE_BYTES + 256);
            }
            let line = init_decode_line_bytes(&raw, history);
            Some((raw, line))
        }
        Err(_) => None,
    }
}

/// Asks one wizard step: prints `prompt`, reads a line, parses it.
/// Reprompts up to [`INIT_MAX_ATTEMPTS`] on parse errors, then aborts;
/// EOF aborts immediately. Prompts go to `output` (stdout at runtime) so
/// piped-stdin runs still show the questions.
///
/// Whenever decoding changed what the canonical-TTY kernel echoed (see
/// [`init_line_needs_redraw`]), the decoded value is redrawn to `output`
/// before parsing, so the display always carries the submitted answer
/// instead of the raw echo. A redraw that cannot be written aborts the
/// prompt fail-closed rather than accepting a value the user never saw.
///
/// `history` carries the previous successful answers in this wizard run
/// for `Up`/`Down` recall (appended on success only; failed attempts never
/// pollute recall).
///
/// Retained for the bare-input contract and the output-error test; the
/// interactive wizard now prompts through [`init_ask_option_with_input`].
#[allow(dead_code)]
pub(crate) fn init_ask<T>(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    prompt: &str,
    parse: impl Fn(&str) -> Result<T, String>,
    history: &mut Vec<String>,
) -> Result<T, String> {
    for attempt in 1..=INIT_MAX_ATTEMPTS {
        let _ = writeln!(output, "{prompt}");
        let _ = output.flush();
        match init_read_line_with_history(input, history) {
            Some((raw, line)) => {
                // Esc cancels here too (see `init_ask_option`): bare `ESC`
                // aborts the prompt instead of parsing an empty answer.
                if raw == [0x1b] {
                    return Err("bitty init: aborted (cancelled)".to_string());
                }
                if init_line_needs_redraw(&raw, &line)
                    && (writeln!(output, "  (read as {line:?})").is_err()
                        || output.flush().is_err())
                {
                    return Err("bitty init: aborted (output error)".to_string());
                }
                match parse(&line) {
                    Ok(value) => {
                        if !line.is_empty() {
                            history.push(line);
                        }
                        return Ok(value);
                    }
                    Err(err) => {
                        let _ = writeln!(
                            output,
                            "  ({err} — try again [{attempt}/{INIT_MAX_ATTEMPTS}])"
                        );
                    }
                }
            }
            None => return Err("bitty init: aborted (end of input)".to_string()),
        }
    }
    Err(format!(
        "bitty init: aborted (too many invalid answers, limit {INIT_MAX_ATTEMPTS})"
    ))
}

/// One entry in an init option list (phase 1 of #1806).
///
/// `label` is shown verbatim (so rows stay greppable with and without
/// color); `value_text` is the text fed to the step parser when this entry
/// is selected via Enter or a number fast path. `style_fg`/`style_bg` carry
/// an optional preview style from the data model (theme presets); entries
/// without style fall back to a colored selection marker.
pub(crate) struct InitOptionItem {
    /// Display label (verbatim, greppable).
    pub(crate) label: String,
    /// Parser input selected by this entry.
    pub(crate) value_text: String,
    /// Optional preview foreground (theme presets).
    pub(crate) style_fg: Option<[u8; 3]>,
    /// Optional preview background (theme presets).
    pub(crate) style_bg: Option<[u8; 3]>,
}

/// Pure color decision for tests: mirrors [`crate::color::cli_color_enabled_impl`]
/// without touching the environment or probing the terminal.
pub(crate) fn init_color_enabled_impl(
    no_color_flag: bool,
    no_color_env: bool,
    term_is_dumb: bool,
    stdout_is_tty: bool,
) -> bool {
    crate::color::cli_color_enabled_impl(no_color_flag, no_color_env, term_is_dumb, stdout_is_tty)
}

/// Whether ANSI emphasis is allowed in init option lists.
///
/// Unified CLI gate only, no new mechanism: explicit `--no-color` (any of
/// the shared per-verb flags, set in lockstep for a pre-word flag),
/// `NO_COLOR`, `TERM=dumb`, or piped stdout disables. Mirrors
/// [`crate::color::cli_color_enabled`].
pub(crate) fn init_color_enabled(no_color_flag: bool) -> bool {
    let no_color_env = std::env::var("NO_COLOR").is_ok();
    let term_is_dumb =
        matches!(std::env::var("TERM"), Ok(term) if term.trim().eq_ignore_ascii_case("dumb"));
    let stdout_is_tty = std::io::stdout().is_terminal();
    init_color_enabled_impl(no_color_flag, no_color_env, term_is_dumb, stdout_is_tty)
}

/// Renders one option label: theme entries preview in their own style
/// (truecolor foreground on background) when `color` allows; other selected
/// entries render bold; everything else (including all output when `color`
/// is false) stays plain so piped output stays byte-identical.
fn init_style_label(item: &InitOptionItem, selected: bool, color: bool) -> String {
    if color {
        if let (Some(fg), Some(bg)) = (item.style_fg, item.style_bg) {
            return format!(
                "\u{1b}[38;2;{};{};{}m\u{1b}[48;2;{};{};{}m{}\u{1b}[0m",
                fg[0], fg[1], fg[2], bg[0], bg[1], bg[2], item.label
            );
        }
        if selected {
            return format!("\u{1b}[1m{}\u{1b}[0m", item.label);
        }
    }
    item.label.clone()
}

/// Option-list navigation direction (phase 1 of #1806).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitOptionNav {
    /// Move the cursor one entry up (wraps).
    Up,
    /// Move the cursor one entry down (wraps).
    Down,
}

/// Detects one pure navigation input for [`init_ask_option_with_input`].
///
/// `j`/`J` move down, `k`/`K` move up; a raw line that is exactly one
/// `ESC`-led sequence mapping to Up/Down via [`init_parse_escape_at`]
/// (arrows with any modifiers, application-cursor variants) navigates too.
/// Reuses the existing escape parser instead of reimplementing it; anything
/// else (including `h`/`l`, Left/Right, typed values) is not navigation and
/// falls through to the normal decode/parse path.
fn init_option_nav(raw: &[u8], trimmed: &str) -> Option<InitOptionNav> {
    if trimmed == "j" || trimmed == "J" {
        return Some(InitOptionNav::Down);
    }
    if trimmed == "k" || trimmed == "K" {
        return Some(InitOptionNav::Up);
    }
    if raw.is_empty() || raw[0] != 0x1b {
        return None;
    }
    let (action, consumed) = init_parse_escape_at(raw, 0);
    if consumed != raw.len() {
        return None;
    }
    match action {
        InitEscapeAction::Up => Some(InitOptionNav::Up),
        InitEscapeAction::Down => Some(InitOptionNav::Down),
        _ => None,
    }
}

/// How long the TTY key loop waits for the rest of an `ESC`-led burst
/// before treating a lone `ESC` as cancel (live TTY only; headless tests
/// terminate on EOF instead so they never sleep).
pub(crate) const INIT_KEY_WAIT_MS: u16 = 50;

/// Whether an `ESC`-led byte run is a complete key sequence versus a
/// truncated prefix that needs more bytes.
///
/// Grammar mirror of [`init_parse_escape_at`] (same introducers, same
/// terminators): CSI is complete once a final byte (`0x40..=0x7e`) arrives
/// past the introducer, SS3 needs its third byte, OSC/DCS/SOS/PM/APC need
/// `BEL` or `ESC \`, charset introductions need three bytes, and anything
/// else (`ESC` plus one printable Alt prefix) is one complete key. Bare
/// `ESC` is never complete: the caller waits (poll timeout on a TTY, EOF
/// headlessly) before treating it as cancel.
///
/// (Unix-dispatched plus headless-tested: non-Unix binaries only reach this
/// through tests, hence the dead-code allowance there.)
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn init_escape_burst_complete(raw: &[u8]) -> bool {
    if raw.is_empty() || raw[0] != 0x1b {
        return true;
    }
    if raw.len() == 1 {
        return false;
    }
    match raw[1] {
        b'[' => {
            // CSI: complete once a final byte arrives past the introducer;
            // parameters and intermediates alone are truncated.
            raw[2..].iter().any(|byte| (0x40..=0x7e).contains(byte))
        }
        b'O' => raw.len() >= 3,
        b']' | b'P' | b'X' | b'^' | b'_' => {
            // Complete on `BEL` or `ESC \` like the escape parser.
            raw.windows(2).any(|pair| pair == [0x1b, b'\\']) || raw.contains(&0x07)
        }
        b'(' | b')' | b'#' | b'%' => raw.len() >= 3,
        // Alt prefix: `ESC` plus one character is a complete key.
        _ => true,
    }
}

/// Unix TTY cbreak guard for the single-keypress picker loop (#2136).
///
/// Disables canonical mode and echo on stdin while keeping `ISIG`, so keys
/// arrive immediately and `Ctrl-C` still kills exactly like the line loop.
/// Also takes stdin `O_NONBLOCK` so the loop's buffer peek never blocks:
/// `StdinLock` buffers ahead of the kernel queue (one `read` can swallow a
/// whole escape burst), and every readiness check must see buffered bytes
/// first. Restores modes and flags on drop, including on early returns.
#[cfg(unix)]
pub(crate) struct InitRawGuard {
    original_termios: nix::sys::termios::Termios,
    original_flags: nix::fcntl::OFlag,
}

/// Enters cbreak mode on stdin without terminal signals (`ISIG` cleared) so
/// `Ctrl-C` delivers `0x03` into the picker key loops for frame cleanup and
/// `Drop`-based restoration instead of raising `SIGINT`. `None` when stdin has
/// no termios to take (piped, closed, or setup failed): the caller keeps the
/// line loop. A half-applied setup restores what it changed before returning
/// `None`.
#[cfg(unix)]
pub(crate) fn init_raw_guard() -> Option<InitRawGuard> {
    use std::os::unix::io::AsFd as _;
    let stdin = std::io::stdin();
    let fd = stdin.as_fd();
    let original_termios = nix::sys::termios::tcgetattr(fd).ok()?;
    let mut single = original_termios.clone();
    single.local_flags.remove(
        nix::sys::termios::LocalFlags::ICANON
            | nix::sys::termios::LocalFlags::ECHO
            | nix::sys::termios::LocalFlags::ISIG,
    );
    nix::sys::termios::tcsetattr(fd, nix::sys::termios::SetArg::TCSADRAIN, &single).ok()?;
    let flags_raw = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFL).ok()?;
    let original_flags = nix::fcntl::OFlag::from_bits_truncate(flags_raw);
    if nix::fcntl::fcntl(
        fd,
        nix::fcntl::FcntlArg::F_SETFL(original_flags | nix::fcntl::OFlag::O_NONBLOCK),
    )
    .is_err()
    {
        let _ = nix::sys::termios::tcsetattr(
            fd,
            nix::sys::termios::SetArg::TCSADRAIN,
            &original_termios,
        );
        return None;
    }
    Some(InitRawGuard {
        original_termios,
        original_flags,
    })
}

/// Enters single-keypress input for the pickers on a live Windows console
/// (CTX-1755 Windows follow-up, bitty#3310), clearing the same console bits
/// Unix clears through `termios` and enabling virtual-terminal input in the
/// reviewed `bitty-winjob` console adapter.
///
/// Clears line input, echo, processed input, and quick-edit and enables
/// virtual-terminal input so arrow keys arrive as the ANSI sequences the
/// pickers already parse; enables virtual-terminal output so the in-place
/// repaint's cursor-up/clear-line work in a stock console host. `None` when
/// stdin or stdout is not a console or the host rejects a mode (an older
/// conhost without VT input): the caller keeps the line loop.
#[cfg(windows)]
pub(crate) fn init_raw_guard() -> Option<bitty_winjob::PickerConsoleGuard> {
    bitty_winjob::enter_picker_input().ok()
}

#[cfg(unix)]
impl Drop for InitRawGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsFd as _;
        let stdin = std::io::stdin();
        let fd = stdin.as_fd();
        let _ = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFL(self.original_flags));
        let _ = nix::sys::termios::tcsetattr(
            fd,
            nix::sys::termios::SetArg::TCSADRAIN,
            &self.original_termios,
        );
    }
}

/// Whether stdin has a key waiting, blocking at most `timeout_ms`.
///
/// Buffered bytes count before the platform queue: `StdinLock` reads ahead,
/// so a readiness poll alone misses a swallowed escape burst. With the Unix
/// guard's `O_NONBLOCK` the buffer peek never blocks.
#[cfg(unix)]
pub(crate) fn init_stdin_poll_ready(input: &mut dyn std::io::BufRead, timeout_ms: u16) -> bool {
    if matches!(input.fill_buf(), Ok(buf) if !buf.is_empty()) {
        return true;
    }
    use std::os::unix::io::AsFd as _;
    let stdin = std::io::stdin();
    let mut fds = [nix::poll::PollFd::new(
        stdin.as_fd(),
        nix::poll::PollFlags::POLLIN,
    )];
    matches!(
        nix::poll::poll(&mut fds, nix::poll::PollTimeout::from(timeout_ms)),
        Ok(count) if count > 0
    )
}

/// [`init_stdin_poll_ready`] on a live Windows console.
///
/// The console input handle is waitable and signaled when a key is available;
/// the same 50 ms bound lets the key loop notice a bare `ESC` without a second
/// grammar. Buffered bytes still win first, mirroring Unix.
#[cfg(windows)]
pub(crate) fn init_stdin_poll_ready(input: &mut dyn std::io::BufRead, timeout_ms: u16) -> bool {
    // Ask the console queue instead of the reader: `fill_buf()` would read
    // and block past the timeout, so a lone `ESC` would never reach the
    // cancellation branch until another key arrived. Only a queued key-down
    // counts as ready, so a stale key-up or focus record cannot make the next
    // read block. Bytes a previous read already buffered are drained by the
    // key loop after this bounded wait, which is exactly the escape-burst
    // timing the grammar expects.
    let _ = input;
    if bitty_winjob::input_pending() {
        return true;
    }
    bitty_winjob::wait_for_key(u32::from(timeout_ms))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn init_stdin_poll_ready(_input: &mut dyn std::io::BufRead, _timeout_ms: u16) -> bool {
    false
}

/// Readiness wait with no timeout (the Unix `WouldBlock` arm).
#[cfg(unix)]
fn init_stdin_wait_blocking(input: &mut dyn std::io::BufRead) -> bool {
    use std::os::unix::io::AsFd as _;
    let stdin = std::io::stdin();
    let mut fds = [nix::poll::PollFd::new(
        stdin.as_fd(),
        nix::poll::PollFlags::POLLIN,
    )];
    if let Ok(buffer) = input.fill_buf() {
        if !buffer.is_empty() {
            return true;
        }
    }
    matches!(
        nix::poll::poll(&mut fds, nix::poll::PollTimeout::NONE),
        Ok(count) if count > 0
    )
}

/// [`init_stdin_wait_blocking`] for a Windows console.
///
/// Console reads in virtual-terminal input mode do not report `WouldBlock`,
/// so this arm is a safety net: it keeps the documented "wait for input"
/// meaning instead of mistaking a slow reader for EOF.
#[cfg(windows)]
fn init_stdin_wait_blocking(input: &mut dyn std::io::BufRead) -> bool {
    loop {
        if init_stdin_poll_ready(input, INIT_KEY_WAIT_MS) {
            return true;
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn init_stdin_wait_blocking(_input: &mut dyn std::io::BufRead) -> bool {
    false
}

/// Reads one stdin byte for the key loop, waiting as long as needed.
/// `None` on EOF or fatal I/O error.
///
/// Unix TTY stdin is `O_NONBLOCK` under the raw guard, so an empty moment
/// surfaces as `WouldBlock`: park in `poll` instead of spinning or (worse)
/// mistaking a thinking user for EOF.
///
/// (Used on Unix and by `BufRead` callers/tests; live Windows consoles read
/// directly through `bitty_winjob::PickerConsoleGuard`.)
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn init_key_read_byte(input: &mut dyn std::io::BufRead) -> Option<u8> {
    let mut byte = [0u8; 1];
    loop {
        match input.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => return Some(byte[0]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if !init_stdin_wait_blocking(input) {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

/// Queue of unread console bytes carried across consecutive `bitty init`
/// prompts so a multi-character `ReadConsoleW` refill never drops trailing
/// input when a picker's temporary console-mode guard drops (bitty#3314).
#[cfg(windows)]
#[derive(Debug, Default)]
pub(crate) struct InitPendingQueue(bitty_winjob::ConsoleInputQueue);

#[cfg(windows)]
impl InitPendingQueue {
    pub(crate) fn as_slices(&self) -> (&[u8], &[u8]) {
        self.0.as_slices()
    }

    pub(crate) fn consume(&mut self, amt: usize) {
        self.0.consume(amt);
    }

    pub(crate) fn flush_pending(&mut self) {
        self.0.flush_pending();
    }
}

#[cfg(not(windows))]
#[derive(Debug, Default)]
pub(crate) struct InitPendingQueue(std::collections::VecDeque<u8>);

#[cfg(not(windows))]
impl InitPendingQueue {
    #[cfg(test)]
    pub(crate) fn from_bytes(bytes: &[u8]) -> Self {
        Self(bytes.iter().copied().collect())
    }

    pub(crate) fn as_slices(&self) -> (&[u8], &[u8]) {
        self.0.as_slices()
    }

    pub(crate) fn consume(&mut self, amt: usize) {
        let drop_len = amt.min(self.0.len());
        self.0.drain(..drop_len);
    }

    pub(crate) fn flush_pending(&mut self) {}
}

/// Shared prompt input wrapper that preserves unread decoded bytes across
/// picker -> picker and picker -> line-input prompt boundaries (bitty#3314).
///
/// Implements [`std::io::Read`] and [`std::io::BufRead`] so line-input
/// prompts consume buffered bytes before reading from `inner`. Standalone
/// `CR` bytes (what VT-mode `ReadConsoleW` delivers for Enter) are normalized
/// to `LF` during line-mode reads, while `CRLF` stays a single line ending.
pub(crate) struct InitSessionInput<'a> {
    inner: &'a mut dyn std::io::BufRead,
    pending: InitPendingQueue,
}

impl<'a> InitSessionInput<'a> {
    pub(crate) fn new(inner: &'a mut dyn std::io::BufRead) -> Self {
        Self {
            inner,
            pending: InitPendingQueue::default(),
        }
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn with_pending(inner: &'a mut dyn std::io::BufRead, bytes: &[u8]) -> Self {
        Self {
            inner,
            pending: InitPendingQueue::from_bytes(bytes),
        }
    }
}

impl std::io::BufRead for InitSessionInput<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.pending.as_slices().0.is_empty() {
            // Transitioning from raw picker reads to line reads: surface any
            // dangling high surrogate as U+FFFD before reading from `inner`.
            self.pending.flush_pending();
        }
        let (front, back) = self.pending.as_slices();
        if let Some(first) = front.first().copied() {
            if first == b'\r' {
                let next = front.get(1).or_else(|| back.first()).copied();
                if next == Some(b'\n') {
                    return Ok(&front[..1]);
                }
                return Ok(b"\n");
            }
            let end = front
                .iter()
                .position(|&b| b == b'\r')
                .unwrap_or(front.len());
            return Ok(&front[..end]);
        }
        self.inner.fill_buf()
    }

    fn consume(&mut self, amt: usize) {
        if !self.pending.as_slices().0.is_empty() {
            self.pending.consume(amt);
        } else {
            self.inner.consume(amt);
        }
    }
}

impl std::io::Read for InitSessionInput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let avail = std::io::BufRead::fill_buf(self)?;
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        std::io::BufRead::consume(self, n);
        Ok(n)
    }
}

/// Single-byte key source for the interactive pickers.
///
/// Unix and headless tests read through a [`std::io::BufRead`] paired with a
/// readiness probe; Windows live consoles read and wait through
/// `bitty_winjob::PickerConsoleGuard` plus the session's shared
/// `bitty_winjob::ConsoleInputQueue` so multi-byte VT sequences (arrows,
/// Home/End/Delete) returned in one `ReadConsoleW` call are never stranded
/// inside `StdinLock`'s hidden buffer or dropped across prompt boundaries
/// (bitty#3314).
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
enum InitKeySource<'a> {
    #[cfg_attr(not(unix), allow(dead_code))]
    BufRead {
        input: &'a mut dyn std::io::BufRead,
        wait_for_more: &'a mut dyn FnMut(&mut dyn std::io::BufRead) -> bool,
    },
    #[cfg(windows)]
    WindowsConsole {
        guard: &'a mut bitty_winjob::PickerConsoleGuard,
        pending: &'a mut bitty_winjob::ConsoleInputQueue,
    },
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
impl InitKeySource<'_> {
    fn read_byte(&mut self) -> Option<u8> {
        match self {
            Self::BufRead { input, .. } => init_key_read_byte(&mut **input),
            #[cfg(windows)]
            Self::WindowsConsole { guard, pending } => guard.read_key_byte(pending),
        }
    }

    fn wait_for_more(&mut self) -> bool {
        match self {
            Self::BufRead {
                input,
                wait_for_more,
            } => wait_for_more(&mut **input),
            #[cfg(windows)]
            Self::WindowsConsole { guard, pending } => {
                guard.wait_for_key_byte(pending, u32::from(INIT_KEY_WAIT_MS))
            }
        }
    }
}

/// Live picker preview hook (issue #2435).
///
/// Called once per rendered picker frame with the entry under the cursor,
/// before the frame is painted: the theme step applies the candidate as a
/// non-persistent preview and returns one themed chrome strip for the frame,
/// so in-place repaints keep a constant height. `None` keeps a step
/// preview-free (every non-theme step, and every non-interactive run).
pub(crate) type InitPickerPreviewLine<'a> = &'a mut dyn FnMut(&InitOptionItem) -> Option<String>;

/// Queries the live terminal window dimensions `(rows, optional cols)`
/// when repainting in place and `ws_row > 0`.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn init_live_terminal_winsize(inplace: bool) -> Option<(u16, Option<u16>)> {
    #[cfg(unix)]
    if inplace {
        let winsize = rustix::termios::tcgetwinsize(std::io::stdout())
            .or_else(|_| rustix::termios::tcgetwinsize(std::io::stdin()));
        if let Ok(ws) = winsize {
            if ws.ws_row > 0 {
                return Some((ws.ws_row, (ws.ws_col > 0).then_some(ws.ws_col)));
            }
        }
    }
    #[cfg(windows)]
    if inplace {
        if let Some((rows, cols)) = bitty_winjob::viewport_size() {
            return Some((rows, Some(cols)));
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = inplace;
    None
}

/// Bounded visible option rows for a terminal `rows` high.
///
/// Reserves the picker chrome and clamps into
/// `[INIT_PICKER_MIN_VISIBLE, INIT_PICKER_DEFAULT_MAX_VISIBLE]`, so a short
/// window still paints a usable window and a tall one never over-renders.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn init_picker_rows_for_window(rows: u16) -> usize {
    (rows as usize)
        .saturating_sub(INIT_PICKER_CHROME_ROWS)
        .clamp(INIT_PICKER_MIN_VISIBLE, INIT_PICKER_DEFAULT_MAX_VISIBLE)
}

/// Repaints an interactive picker/multiselect block in place, moving up
/// `rendered` physical rows and returning the newly painted physical height.
#[cfg_attr(not(unix), allow(dead_code))]
fn init_paint_inplace_frame(
    output: &mut dyn std::io::Write,
    block: &[String],
    inplace: bool,
    rendered: usize,
    cols: Option<u16>,
) -> usize {
    let new_physical = if inplace {
        init_frame_physical_rows(block, cols)
    } else {
        block.len()
    };
    if inplace && rendered > 0 {
        let _ = write!(output, "\x1b[{rendered}A");
    }
    for line in block {
        if inplace {
            if init_line_physical_rows(line, cols) > 1 {
                let _ = write!(output, "\r\x1b[K{line}\x1b[K\n");
            } else {
                let _ = write!(output, "\r\x1b[K{line}\n");
            }
        } else {
            let _ = writeln!(output, "{line}");
        }
    }
    if inplace && rendered > new_physical {
        let _ = write!(output, "\r\x1b[J");
    }
    let _ = output.flush();
    new_physical
}

/// Returns the inclusive-start, exclusive-end sliding window keeping `cursor`
/// centered when `total > max_visible` and keeping window height constant.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn init_picker_window(
    total: usize,
    cursor: usize,
    max_visible: usize,
) -> (usize, usize) {
    if total == 0 || max_visible == 0 || total <= max_visible {
        return (0, total);
    }
    let bounded_cursor = cursor.min(total - 1);
    let half = max_visible / 2;
    let mut start = bounded_cursor.saturating_sub(half);
    if start + max_visible > total {
        start = total - max_visible;
    }
    (start, start + max_visible)
}

/// Chrome tiers a picker frame retires, in order, until it fits a short
/// viewport: the live preview and reprompt notice go first, then the window
/// range indicator and key hint, then the typed-input echo. The prompt and the
/// windowed entries always stay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) enum InitPickerChrome {
    /// Every line: prompt, entries, range indicator, hint, preview, notice, typed.
    Full,
    /// Drops the live preview line and any reprompt notice.
    Compact,
    /// Prompt, entries and the typed-input echo only.
    Essential,
    /// Prompt and the windowed entries only; the smallest frame available.
    Bare,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl InitPickerChrome {
    /// Tiers in retirement order, most complete first.
    const TIERS: [Self; 4] = [Self::Full, Self::Compact, Self::Essential, Self::Bare];
    fn shows_optional_lines(self) -> bool {
        matches!(self, Self::Full)
    }

    fn shows_navigation_lines(self) -> bool {
        matches!(self, Self::Full | Self::Compact)
    }

    fn shows_typed_input(self) -> bool {
        matches!(self, Self::Full | Self::Compact | Self::Essential)
    }
}

/// Renders one key-loop picker frame: `prompt`, the windowed entries with the
/// cursor marker, an optional window range indicator, the navigation hint, the
/// optional live preview line, and the typed line.
///
/// `chrome` selects how much optional decoration the frame carries, so a short
/// viewport can drop the preview, hint and typed echo before losing entries.
///
/// (Unix-dispatched plus headless-tested: non-Unix binaries only reach this
/// through tests, hence the dead-code allowance there.)
#[cfg_attr(not(unix), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn init_picker_block(
    prompt: &str,
    options: &[InitOptionItem],
    cursor: usize,
    max_visible: usize,
    color: bool,
    numbered: bool,
    typed: &str,
    preview_line: Option<&str>,
    notice: Option<&str>,
    chrome: InitPickerChrome,
) -> Vec<String> {
    let (start, end) = init_picker_window(options.len(), cursor, max_visible);
    let mut block = Vec::with_capacity((end - start) + 5);
    block.push(prompt.to_string());
    for (index, item) in options.iter().enumerate().take(end).skip(start) {
        let selected = index == cursor;
        let marker = if selected {
            if color { "\u{1b}[36m>\u{1b}[0m" } else { ">" }
        } else {
            " "
        };
        let label = init_style_label(item, selected, color);
        if numbered {
            block.push(format!("{marker} {}) {label}", index + 1));
        } else {
            block.push(format!("{marker} {label}"));
        }
    }
    if chrome.shows_navigation_lines() && (start > 0 || end < options.len()) {
        block.push(format!(
            "  ({}-{end} of {} options — scroll with j/k or arrows)",
            start + 1,
            options.len()
        ));
    }
    if chrome.shows_navigation_lines() {
        if numbered {
            block.push("  (j/k or arrows move, Enter selects, number picks)".to_string());
        } else {
            block.push("  (j/k or arrows move, Enter selects, or type a value)".to_string());
        }
    }
    if chrome.shows_optional_lines() {
        if let Some(line) = preview_line {
            block.push(line.to_string());
        }
        if let Some(message) = notice {
            block.push(message.to_string());
        }
    }
    if chrome.shows_typed_input() {
        block.push(format!("  (typed: {typed})"));
    }
    block
}

/// Picks the tallest picker frame `render` can build that fits `safe_rows`
/// physical rows at `cols`.
///
/// Entries are retired first (the sliding window keeps the cursor entry
/// visible), then [`InitPickerChrome::Compact`] drops the preview/notice,
/// [`InitPickerChrome::Essential`] drops the range indicator and hint, and
/// [`InitPickerChrome::Bare`] drops the typed-input echo. When even one entry
/// cannot fit (a window shorter than two rows, or an entry wider than the
/// terminal) the smallest renderable frame is returned, because a picker still
/// needs a prompt and an entry to be usable.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn init_fit_picker_frame(
    mut render: impl FnMut(usize, InitPickerChrome) -> Vec<String>,
    max_visible: usize,
    safe_rows: usize,
    cols: Option<u16>,
) -> Vec<String> {
    for chrome in InitPickerChrome::TIERS {
        let mut visible = max_visible.max(1);
        loop {
            let block = render(visible, chrome);
            if init_frame_physical_rows(&block, cols) <= safe_rows {
                return block;
            }
            if visible <= 1 {
                break;
            }
            visible -= 1;
        }
    }
    render(1, InitPickerChrome::Bare)
}

/// Runs one key-loop submit: the typed buffer wins, else the cursor entry;
/// numbered lists resolve a typed `1..=N` to its entry exactly like the line
/// loop. Returns `Some` on success or abort (the loop returns it) and `None`
/// on a repromptable failure (buffer cleared, notice set, loop continues).
///
/// (Unix-dispatched plus headless-tested: non-Unix binaries only reach this
/// through tests, hence the dead-code allowance there.)
#[cfg_attr(not(unix), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn init_picker_submit<T>(
    output: &mut dyn std::io::Write,
    options: &[InitOptionItem],
    cursor: usize,
    numbered: bool,
    parse: impl Fn(&str) -> Result<T, String>,
    history: &mut Vec<String>,
    typed: &mut String,
    failures: &mut usize,
    notice: &mut Option<String>,
) -> Option<Result<T, String>> {
    let candidate: String = if typed.is_empty() {
        options[cursor].value_text.clone()
    } else if numbered {
        match typed.parse::<usize>() {
            Ok(number) if number >= 1 && number <= options.len() => {
                options[number - 1].value_text.clone()
            }
            _ => typed.clone(),
        }
    } else {
        typed.clone()
    };
    match parse(&candidate) {
        Ok(value) => {
            if !typed.is_empty() {
                history.push(std::mem::take(typed));
            }
            Some(Ok(value))
        }
        Err(err) => {
            *failures += 1;
            typed.clear();
            if *failures >= INIT_MAX_ATTEMPTS {
                Some(Err(format!(
                    "bitty init: aborted (too many invalid answers, limit {INIT_MAX_ATTEMPTS})"
                )))
            } else {
                *notice = Some(format!(
                    "  ({err} — try again [{failures}/{INIT_MAX_ATTEMPTS}])"
                ));
                let _ = output.flush();
                None
            }
        }
    }
}

/// Asks one wizard step with single-keypress navigation (TTY picker behind
/// [`init_ask_option_with_input`], #2136).
///
/// Renders the same prompt, entries, marker, and hint as the line loop plus
/// a `(typed: …)` line, then reads keys immediately (the caller holds the
/// cbreak guard; no Enter needed to move):
/// - `j`/`Down` and `k`/`Up` move the cursor (wrapping); arrows carry any
///   modifiers and application-cursor variants via [`init_parse_escape_at`].
/// - `Enter` submits: the typed buffer when non-empty (numbered fast path
///   and value parsing behave exactly like the line loop), else the cursor
///   entry.
/// - Printable input accumulates into the typed buffer (`Backspace` erases);
///   lowercase `j`/`k` navigate only from an empty buffer so values starting
///   with other letters type naturally, and uppercase `J`/`K` are always
///   text (the hint advertises lowercase) so names like `JetBrains` stay
///   enterable. A pasted burst decodes through [`init_decode_line_bytes`]
///   like a line-loop line.
/// - `Esc` cancels, `Ctrl-D`/EOF aborts, other controls are ignored.
/// - Navigation never consumes an attempt; [`INIT_MAX_ATTEMPTS`]
///   repromptable failures abort like the line loop.
///
/// `inplace` repaints the frame in place (cursor-up plus clear-line, cursor
/// hidden while looping) for live TTYs; otherwise every frame appends so
/// piped output stays a plain transcript. `wait_for_more` decides whether an
/// `ESC`-led prefix has more bytes coming (poll timeout on a TTY,
/// EOF-terminated headlessly). `preview` is the optional live preview hook
/// (issue #2435): it runs once per frame with the entry under the cursor
/// before painting, and its returned line joins the frame.
///
/// (Unix-dispatched plus headless-tested: non-Unix binaries only reach this
/// through tests, hence the dead-code allowance there.)
#[cfg_attr(not(unix), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn init_picker_key_loop<T>(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    prompt: &str,
    options: &[InitOptionItem],
    default_index: usize,
    color: bool,
    numbered: bool,
    parse: impl Fn(&str) -> Result<T, String>,
    history: &mut Vec<String>,
    inplace: bool,
    wait_for_more: &mut dyn FnMut(&mut dyn std::io::BufRead) -> bool,
    preview: Option<InitPickerPreviewLine<'_>>,
) -> Result<T, String> {
    init_picker_key_loop_impl(
        &mut InitKeySource::BufRead {
            input,
            wait_for_more,
        },
        output,
        prompt,
        options,
        default_index,
        None,
        &mut || init_live_terminal_winsize(inplace),
        color,
        numbered,
        parse,
        history,
        inplace,
        preview,
    )
}

/// [`init_picker_key_loop`] backed directly by the live Windows console guard
/// so multi-byte VT sequences never split across `StdinLock` and
/// `PeekConsoleInputW` (bitty#3314).
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn init_picker_key_loop_console<T>(
    console: &mut bitty_winjob::PickerConsoleGuard,
    pending: &mut bitty_winjob::ConsoleInputQueue,
    output: &mut dyn std::io::Write,
    prompt: &str,
    options: &[InitOptionItem],
    default_index: usize,
    color: bool,
    numbered: bool,
    parse: impl Fn(&str) -> Result<T, String>,
    history: &mut Vec<String>,
    inplace: bool,
    preview: Option<InitPickerPreviewLine<'_>>,
) -> Result<T, String> {
    init_picker_key_loop_impl(
        &mut InitKeySource::WindowsConsole {
            guard: console,
            pending,
        },
        output,
        prompt,
        options,
        default_index,
        None,
        &mut || init_live_terminal_winsize(inplace),
        color,
        numbered,
        parse,
        history,
        inplace,
        preview,
    )
}

/// [`init_picker_key_loop`] with an explicit fixed `max_visible` window bound.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn init_picker_key_loop_with_max_visible<T>(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    prompt: &str,
    options: &[InitOptionItem],
    default_index: usize,
    max_visible: usize,
    color: bool,
    numbered: bool,
    parse: impl Fn(&str) -> Result<T, String>,
    history: &mut Vec<String>,
    inplace: bool,
    wait_for_more: &mut dyn FnMut(&mut dyn std::io::BufRead) -> bool,
    preview: Option<InitPickerPreviewLine<'_>>,
) -> Result<T, String> {
    init_picker_key_loop_impl(
        &mut InitKeySource::BufRead {
            input,
            wait_for_more,
        },
        output,
        prompt,
        options,
        default_index,
        Some(max_visible),
        &mut || None,
        color,
        numbered,
        parse,
        history,
        inplace,
        preview,
    )
}

/// [`init_picker_key_loop`] driven by an injectable live viewport probe for
/// resize-during-navigation tests.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn init_picker_key_loop_with_viewport<T>(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    prompt: &str,
    options: &[InitOptionItem],
    default_index: usize,
    query_winsize: &mut dyn FnMut() -> Option<(u16, Option<u16>)>,
    color: bool,
    numbered: bool,
    parse: impl Fn(&str) -> Result<T, String>,
    history: &mut Vec<String>,
    inplace: bool,
    wait_for_more: &mut dyn FnMut(&mut dyn std::io::BufRead) -> bool,
    preview: Option<InitPickerPreviewLine<'_>>,
) -> Result<T, String> {
    init_picker_key_loop_impl(
        &mut InitKeySource::BufRead {
            input,
            wait_for_more,
        },
        output,
        prompt,
        options,
        default_index,
        None,
        query_winsize,
        color,
        numbered,
        parse,
        history,
        inplace,
        preview,
    )
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn init_picker_key_loop_impl<T>(
    keys: &mut InitKeySource<'_>,
    output: &mut dyn std::io::Write,
    prompt: &str,
    options: &[InitOptionItem],
    default_index: usize,
    fixed_max_visible: Option<usize>,
    query_winsize: &mut dyn FnMut() -> Option<(u16, Option<u16>)>,
    color: bool,
    numbered: bool,
    parse: impl Fn(&str) -> Result<T, String>,
    history: &mut Vec<String>,
    inplace: bool,
    mut preview: Option<InitPickerPreviewLine<'_>>,
) -> Result<T, String> {
    assert!(!options.is_empty(), "option list must not be empty");
    let mut cursor = default_index.min(options.len() - 1);
    let mut typed = String::new();
    let mut notice: Option<String> = None;
    let mut failures: usize = 0;
    if inplace {
        let _ = write!(output, "\x1b[?25l");
    }
    let mut rendered: usize = 0;
    let result = loop {
        // Preview the entry under the cursor before painting this frame, so a
        // cursor move and its visible preview land in the same frame.
        let preview_line = match preview.as_mut() {
            Some(hook) => hook(&options[cursor]),
            None => None,
        };
        let (max_visible, window) = match fixed_max_visible {
            Some(explicit) => (explicit, None),
            None => match query_winsize() {
                Some((rows, cols)) => (
                    init_picker_rows_for_window(rows).min(options.len()).max(1),
                    Some((rows, cols)),
                ),
                None => (INIT_PICKER_DEFAULT_MAX_VISIBLE, None),
            },
        };
        // Fit the frame to the live viewport in PHYSICAL rows (wrapped lines
        // included). Entries retire before the chrome, and the chrome tiers
        // below keep the prompt plus the cursor entry on screen even when the
        // window is shorter than the full picker frame.
        let block = match window {
            Some((rows, Some(cols))) => {
                let safe_rows = usize::from(rows).saturating_sub(1).max(1);
                init_fit_picker_frame(
                    |visible, chrome| {
                        init_picker_block(
                            prompt,
                            options,
                            cursor,
                            visible,
                            color,
                            numbered,
                            &typed,
                            preview_line.as_deref(),
                            notice.as_deref(),
                            chrome,
                        )
                    },
                    max_visible,
                    safe_rows,
                    Some(cols),
                )
            }
            _ => init_picker_block(
                prompt,
                options,
                cursor,
                max_visible,
                color,
                numbered,
                &typed,
                preview_line.as_deref(),
                notice.as_deref(),
                InitPickerChrome::Full,
            ),
        };
        let cols = window.and_then(|(_, cols)| cols);
        rendered = init_paint_inplace_frame(output, &block, inplace, rendered, cols);
        // One key: a lone byte, or an `ESC`-led burst.
        let Some(first) = keys.read_byte() else {
            break Err("bitty init: aborted (end of input)".to_string());
        };
        if first == 0x1b {
            let mut key = vec![0x1b];
            loop {
                if init_escape_burst_complete(&key) {
                    break;
                }
                if key.len() >= 64 {
                    break;
                }
                if !keys.wait_for_more() {
                    break;
                }
                match keys.read_byte() {
                    Some(next) => key.push(next),
                    None => break,
                }
            }
            if key == [0x1b] {
                break Err("bitty init: aborted (cancelled)".to_string());
            }
            let (action, consumed) = init_parse_escape_at(&key, 0);
            if consumed == key.len() {
                match action {
                    InitEscapeAction::Up => {
                        cursor = (cursor + options.len() - 1) % options.len();
                        notice = None;
                        continue;
                    }
                    InitEscapeAction::Down => {
                        cursor = (cursor + 1) % options.len();
                        notice = None;
                        continue;
                    }
                    InitEscapeAction::Submit => {
                        if let Some(done) = init_picker_submit(
                            output,
                            options,
                            cursor,
                            numbered,
                            &parse,
                            history,
                            &mut typed,
                            &mut failures,
                            &mut notice,
                        ) {
                            break done;
                        }
                        continue;
                    }
                    _ => {
                        let decoded = init_decode_line_bytes(&key, &[]);
                        if decoded.is_empty() {
                            continue;
                        }
                        typed.push_str(&decoded);
                        notice = None;
                        continue;
                    }
                }
            }
            let decoded = init_decode_line_bytes(&key, &[]);
            if !decoded.is_empty() {
                typed.push_str(&decoded);
                notice = None;
            }
            continue;
        }
        match first {
            b'\r' | b'\n' => {
                if let Some(done) = init_picker_submit(
                    output,
                    options,
                    cursor,
                    numbered,
                    &parse,
                    history,
                    &mut typed,
                    &mut failures,
                    &mut notice,
                ) {
                    break done;
                }
            }
            0x03 => break Err("bitty init: aborted (cancelled)".to_string()),
            0x04 => break Err("bitty init: aborted (end of input)".to_string()),
            0x7f | 0x08 => {
                if typed.pop().is_some() {
                    notice = None;
                }
            }
            b'j' if typed.is_empty() => {
                cursor = (cursor + 1) % options.len();
                notice = None;
            }
            b'k' if typed.is_empty() => {
                cursor = (cursor + options.len() - 1) % options.len();
                notice = None;
            }
            byte if byte < 0x20 => {
                // Remaining C0 controls carry no input: ignore.
            }
            byte => {
                // One printable byte or one UTF-8 character (continuations
                // arrive with their lead; a waiting read stays exact).
                let mut seq = vec![byte];
                if byte >= 0xc0 {
                    let width = if byte >= 0xf0 {
                        4
                    } else if byte >= 0xe0 {
                        3
                    } else {
                        2
                    };
                    for _ in 1..width {
                        match keys.read_byte() {
                            Some(next) => seq.push(next),
                            None => break,
                        }
                    }
                }
                let decoded = init_decode_line_bytes(&seq, &[]);
                if !decoded.is_empty() {
                    typed.push_str(&decoded);
                    notice = None;
                }
            }
        }
    };
    if inplace {
        if rendered > 0 {
            let _ = write!(output, "\x1b[{rendered}A\r\x1b[J");
        }
        let _ = write!(output, "\x1b[?25h");
        let _ = output.flush();
    }
    result
}

/// One already-installed plugin shown (read-only) by the init plugin step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InitInstalledPlugin {
    /// Canonical plugin id from the local store index.
    pub(crate) id: String,
    /// Installed version from the local store index.
    pub(crate) version: String,
    /// Desired load state recorded in the store index.
    pub(crate) enabled: bool,
}

/// Offline plugin inventory for the `bitty init` plugin step (#2436).
///
/// Discovery is read-only and never touches the network: bundled plugins are
/// compiled into the binary, installed plugins come from the local package
/// store index, and the remaining official catalog entries are counted only
/// to state honestly that they need a network install. Only `bundled` ids are
/// selectable for install, so an installed plugin can never be re-installed
/// implicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InitPluginInventory {
    /// Bundled ids (sorted, deduplicated); the only selectable rows.
    pub(crate) bundled: Vec<String>,
    /// Store-index plugins already present locally, excluding bundled ids.
    pub(crate) installed: Vec<InitInstalledPlugin>,
    /// Official catalog ids that need a network install (never fetched here).
    pub(crate) needs_network: Vec<String>,
    /// Bounded fail-soft discovery warning; never aborts the wizard.
    pub(crate) warning: Option<String>,
}

/// Maximum characters kept from one discovery failure detail.
pub(crate) const INIT_PLUGIN_WARNING_MAX_CHARS: usize = 160;

/// Prompt for the plugin inventory and multi-select. It must never imply the
/// bundled set is the complete official catalog (#2436).
const INIT_PLUGIN_PROMPT: &str =
    "Plugins (offline-safe; only bundled plugins install without network):";

/// Bundled group header: shipped in the binary, installable with no fetch.
const INIT_PLUGIN_BUNDLED_HEADER: &str = "  Bundled (install offline, no payload fetch):";

/// Installed group header: already staged in the local package store.
const INIT_PLUGIN_INSTALLED_HEADER: &str = "  Installed (already present locally):";

/// Network group header: official entries deliberately not offered here.
const INIT_PLUGIN_NETWORK_HEADER: &str = "  Needs network (not shown, nothing is fetched):";

/// Explicit empty-group line (never leave a group silently blank).
const INIT_PLUGIN_GROUP_EMPTY: &str = "    none";

/// Maximum installed rows rendered before a counted remainder.
///
/// The store index is byte-bounded but can still hold many records; the init
/// step lists the first few and points at `bitty plugin list` for the rest.
const INIT_PLUGIN_INSTALLED_ROWS_MAX: usize = 8;

/// Explicit no-selection line when the bundled catalog is empty.
const INIT_PLUGIN_NO_BUNDLED: &str = "  No bundled plugins to select; skipping.";

/// Key hint under the bundled-plugin multi-select rows.
const INIT_PLUGIN_MULTISELECT_HINT: &str =
    "  (space toggles, j/k or arrows move, Enter confirms, Esc cancels)";

/// Bounds one discovery failure detail for display: control characters
/// become spaces, the text is trimmed, and only the first
/// [`INIT_PLUGIN_WARNING_MAX_CHARS`] characters survive.
fn init_bounded_plugin_warning(detail: &str) -> String {
    let sanitized: String = detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = sanitized.trim();
    let bounded: String = trimmed
        .chars()
        .take(INIT_PLUGIN_WARNING_MAX_CHARS)
        .collect();
    if bounded.is_empty() {
        "unreadable plugin store".to_string()
    } else if trimmed.chars().count() > INIT_PLUGIN_WARNING_MAX_CHARS {
        format!("{bounded}...")
    } else {
        bounded
    }
}

/// Builds the offline inventory from already-loaded catalog and store data.
///
/// Pure and deterministic so tests can cover bundled-only, installed-only,
/// overlap, and registry-listed states without a real filesystem. A store
/// read failure degrades to bundled-only with the bounded warning, never an
/// abort and never a write.
pub(crate) fn init_plugin_inventory(
    bundled: &[String],
    store: Result<Vec<PluginRecord>, String>,
    official: &[&str],
) -> InitPluginInventory {
    let mut bundled: Vec<String> = bundled.to_vec();
    bundled.sort();
    bundled.dedup();
    let bundled_set: BTreeSet<&str> = bundled.iter().map(String::as_str).collect();

    let (installed, warning) = match store {
        Ok(records) => {
            // BTreeMap keeps deterministic id order and collapses a
            // duplicated record instead of listing the same id twice.
            let mut by_id: BTreeMap<String, InitInstalledPlugin> = BTreeMap::new();
            for record in records {
                if bundled_set.contains(record.plugin_id.as_str()) {
                    continue;
                }
                by_id.insert(
                    record.plugin_id.clone(),
                    InitInstalledPlugin {
                        id: record.plugin_id,
                        version: record.version,
                        enabled: record.enabled,
                    },
                );
            }
            (by_id.into_values().collect::<Vec<_>>(), None)
        }
        Err(detail) => (
            Vec::new(),
            Some(init_bounded_plugin_warning(detail.as_str())),
        ),
    };

    let installed_set: BTreeSet<&str> = installed.iter().map(|row| row.id.as_str()).collect();
    let mut needs_network: Vec<String> = official
        .iter()
        .map(|id| (*id).to_string())
        .filter(|id| !bundled_set.contains(id.as_str()) && !installed_set.contains(id.as_str()))
        .collect();
    needs_network.sort();
    needs_network.dedup();

    InitPluginInventory {
        bundled,
        installed,
        needs_network,
        warning,
    }
}

/// Discovers the offline plugin inventory from the injected environment.
///
/// The only filesystem access is a read of the local store index; no network
/// request is made and nothing is written. A malformed index and a missing
/// data root both leave the bundled catalog usable.
pub(crate) fn init_plugin_inventory_for_env(env: &InitEnv<'_>) -> InitPluginInventory {
    let bundled = bitty_plugin_host::bundled::bundled_ids_sorted();
    let store = match crate::plugin_runtime::effective_store_root_with_platform_env(
        env.xdg_data_home,
        env.home,
        env.localappdata,
        env.appdata,
    ) {
        Some(root) => load_index(&root).map_err(|error| error.to_string()),
        None => Ok(Vec::new()),
    };
    let official: Vec<&str> = bitty_plugin_host::official::official_plugins()
        .iter()
        .map(|entry| entry.id)
        .collect();
    init_plugin_inventory(&bundled, store, &official)
}

/// Renders the three inventory groups in display order.
///
/// `bundled_row` owns the per-row presentation so the TTY multi-select can
/// draw a cursor and checkbox while the line fallback stays a plain list.
fn init_plugin_inventory_groups(
    inventory: &InitPluginInventory,
    bundled_row: &dyn Fn(usize, &str) -> String,
) -> Vec<String> {
    init_plugin_inventory_groups_windowed(inventory, None, bundled_row)
}

/// Secondary-group display mode for bounded multiselect frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) enum InitSecondaryGroups {
    /// Full inventory groups with up to `installed_cap` installed rows (or a
    /// one-line installed summary when `installed_cap == 0`).
    Shown { installed_cap: usize },
    /// Prompt + bundled rows (+ scroll range) + key hint only, omitting secondary
    /// groups when narrow/short terminals cannot fit all sections physically.
    Collapsed,
    /// Only the bundled row window when even `Collapsed` exceeds tiny viewports.
    Minimal,
}

#[cfg_attr(not(unix), allow(dead_code))]
fn init_multiselect_probe_inventory(inventory: &InitPluginInventory) -> InitPluginInventory {
    let widest_id = inventory
        .bundled
        .iter()
        .max_by_key(|id| init_visible_display_width(id))
        .cloned()
        .unwrap_or_default();
    InitPluginInventory {
        bundled: vec![widest_id; inventory.bundled.len()],
        installed: inventory.installed.clone(),
        needs_network: inventory.needs_network.clone(),
        warning: inventory.warning.clone(),
    }
}

/// Computes `(bundled_max_visible, secondary_groups_layout)` for an interactive
/// multiselect frame on a terminal of `(rows, cols)`, counting physical wrapped
/// terminal rows (`init_frame_physical_rows`) so narrow or short viewports never
/// scroll the cursor off-screen or miscount CSI cursor-up distances.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn init_multiselect_layout_for_viewport(
    inventory: &InitPluginInventory,
    rows: u16,
    cols: Option<u16>,
) -> (usize, InitSecondaryGroups) {
    let safe_rows = (rows as usize).saturating_sub(1).max(1);
    let probe = init_multiselect_probe_inventory(inventory);
    let selected = vec![false; probe.bundled.len()];
    let max_bundled_budget = if probe.bundled.is_empty() {
        1
    } else {
        INIT_PICKER_DEFAULT_MAX_VISIBLE.min(probe.bundled.len())
    };
    let min_bundled = if probe.bundled.is_empty() {
        1
    } else {
        INIT_PICKER_MIN_VISIBLE.min(probe.bundled.len()).max(1)
    };

    let fits = |bundled_max: usize, secondary: InitSecondaryGroups| -> bool {
        let block =
            init_multiselect_block_with_layout(&probe, 0, bundled_max, secondary, &selected, false);
        init_frame_physical_rows(&block, cols) <= safe_rows
    };

    let max_installed = INIT_PLUGIN_INSTALLED_ROWS_MAX.min(probe.installed.len());
    for cap in (0..=max_installed).rev() {
        let secondary = InitSecondaryGroups::Shown { installed_cap: cap };
        if fits(min_bundled, secondary) {
            for bundled_max in (min_bundled..=max_bundled_budget).rev() {
                if fits(bundled_max, secondary) {
                    return (bundled_max, secondary);
                }
            }
            return (min_bundled, secondary);
        }
    }

    for bundled_max in (1..=max_bundled_budget).rev() {
        if fits(bundled_max, InitSecondaryGroups::Collapsed) {
            return (bundled_max, InitSecondaryGroups::Collapsed);
        }
    }

    for bundled_max in (1..=max_bundled_budget).rev() {
        if fits(bundled_max, InitSecondaryGroups::Minimal) {
            return (bundled_max, InitSecondaryGroups::Minimal);
        }
    }

    (1, InitSecondaryGroups::Minimal)
}

/// Computes `(bundled_max_visible, installed_cap)` assuming an unwrapped viewport.
#[cfg(test)]
pub(crate) fn init_multiselect_budget_for_window(
    inventory: &InitPluginInventory,
    rows: u16,
) -> (usize, usize) {
    let (bundled_max, secondary) = init_multiselect_layout_for_viewport(inventory, rows, None);
    let installed_cap = match secondary {
        InitSecondaryGroups::Shown { installed_cap } => installed_cap,
        InitSecondaryGroups::Collapsed | InitSecondaryGroups::Minimal => 0,
    };
    (bundled_max, installed_cap)
}

/// Queries live Unix terminal dimensions for the multiselect budget.
#[cfg_attr(not(unix), allow(dead_code))]
fn init_multiselect_layout(
    inventory: &InitPluginInventory,
    inplace: bool,
) -> (usize, InitSecondaryGroups, Option<u16>) {
    if let Some((rows, cols)) = init_live_terminal_winsize(inplace) {
        let (bundled_max, secondary) = init_multiselect_layout_for_viewport(inventory, rows, cols);
        return (bundled_max, secondary, cols);
    }
    (
        INIT_PICKER_DEFAULT_MAX_VISIBLE,
        InitSecondaryGroups::Shown {
            installed_cap: INIT_PLUGIN_INSTALLED_ROWS_MAX,
        },
        None,
    )
}

/// Renders only the bundled group (without secondary groups) for collapsed/minimal
/// viewports.
#[cfg_attr(not(unix), allow(dead_code))]
fn init_plugin_bundled_rows_only(
    inventory: &InitPluginInventory,
    cursor: usize,
    max_visible: usize,
    bundled_row: &dyn Fn(usize, &str) -> String,
) -> Vec<String> {
    let mut lines = Vec::new();
    if inventory.bundled.is_empty() {
        lines.push(INIT_PLUGIN_GROUP_EMPTY.to_string());
    } else {
        let (start, end) = init_picker_window(inventory.bundled.len(), cursor, max_visible);
        for (index, id) in inventory.bundled.iter().enumerate().take(end).skip(start) {
            lines.push(bundled_row(index, id));
        }
        if start > 0 || end < inventory.bundled.len() {
            lines.push(format!(
                "    ({}-{end} of {} bundled plugins)",
                start + 1,
                inventory.bundled.len()
            ));
        }
    }
    lines
}

/// Renders the three inventory groups with an optional sliding window.
///
/// Bounds [`InitPluginInventory::bundled`] and [`InitPluginInventory::installed`]
/// to `(cursor, bundled_max_visible, installed_cap)` when interactive windowing
/// is enabled.
fn init_plugin_inventory_groups_windowed(
    inventory: &InitPluginInventory,
    window: Option<(usize, usize, usize)>,
    bundled_row: &dyn Fn(usize, &str) -> String,
) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(INIT_PLUGIN_BUNDLED_HEADER.to_string());
    if inventory.bundled.is_empty() {
        lines.push(INIT_PLUGIN_GROUP_EMPTY.to_string());
    } else {
        let (start, end) = match window {
            Some((cursor, max_visible, _)) => {
                init_picker_window(inventory.bundled.len(), cursor, max_visible)
            }
            None => (0, inventory.bundled.len()),
        };
        for (index, id) in inventory.bundled.iter().enumerate().take(end).skip(start) {
            lines.push(bundled_row(index, id));
        }
        if start > 0 || end < inventory.bundled.len() {
            lines.push(format!(
                "    ({}-{end} of {} bundled plugins)",
                start + 1,
                inventory.bundled.len()
            ));
        }
    }
    lines.push(INIT_PLUGIN_INSTALLED_HEADER.to_string());
    if inventory.installed.is_empty() {
        lines.push(INIT_PLUGIN_GROUP_EMPTY.to_string());
    } else {
        let installed_cap = match window {
            Some((_, _, cap)) => cap,
            None => INIT_PLUGIN_INSTALLED_ROWS_MAX,
        };
        if installed_cap == 0 {
            let count = inventory.installed.len();
            lines.push(format!(
                "    - {count} installed plugin{} (bitty plugin list)",
                if count == 1 { "" } else { "s" }
            ));
        } else {
            for plugin in inventory.installed.iter().take(installed_cap) {
                lines.push(format!(
                    "    - {} {} ({})",
                    plugin.id,
                    plugin.version,
                    if plugin.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    }
                ));
            }
            if inventory.installed.len() > installed_cap {
                let hidden = inventory.installed.len() - installed_cap;
                lines.push(format!(
                    "    - +{hidden} more installed plugin{} (bitty plugin list)",
                    if hidden == 1 { "" } else { "s" }
                ));
            }
        }
    }
    lines.push(INIT_PLUGIN_NETWORK_HEADER.to_string());
    if inventory.needs_network.is_empty() {
        lines.push(INIT_PLUGIN_GROUP_EMPTY.to_string());
    } else {
        let count = inventory.needs_network.len();
        let verb = if count == 1 {
            "plugin needs"
        } else {
            "plugins need"
        };
        lines.push(format!(
            "    - {count} official {verb} a network install (bitty plugin install <id>)"
        ));
    }
    if let Some(warning) = &inventory.warning {
        lines.push(format!(
            "  warning: installed plugin discovery failed: {warning}; showing bundled plugins only"
        ));
    }
    lines
}

/// Renders one multi-select frame with explicit [`InitSecondaryGroups`] control.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn init_multiselect_block_with_layout(
    inventory: &InitPluginInventory,
    cursor: usize,
    max_visible: usize,
    secondary: InitSecondaryGroups,
    selected: &[bool],
    color: bool,
) -> Vec<String> {
    let format_bundled = |index: usize, id: &str| {
        let is_cursor = index == cursor;
        let marker = if is_cursor {
            if color { "\u{1b}[36m>\u{1b}[0m" } else { ">" }
        } else {
            " "
        };
        let checkbox = if selected.get(index).copied().unwrap_or(false) {
            "[x]"
        } else {
            "[ ]"
        };
        let label = if color && is_cursor {
            format!("\u{1b}[1m{id}\u{1b}[0m")
        } else {
            id.to_string()
        };
        format!("{marker} {checkbox} {label}")
    };
    let mut block = Vec::new();
    match secondary {
        InitSecondaryGroups::Shown { installed_cap } => {
            block.push(INIT_PLUGIN_PROMPT.to_string());
            block.extend(init_plugin_inventory_groups_windowed(
                inventory,
                Some((cursor, max_visible, installed_cap)),
                &format_bundled,
            ));
            block.push(INIT_PLUGIN_MULTISELECT_HINT.to_string());
        }
        InitSecondaryGroups::Collapsed => {
            block.push(INIT_PLUGIN_PROMPT.to_string());
            block.extend(init_plugin_bundled_rows_only(
                inventory,
                cursor,
                max_visible,
                &format_bundled,
            ));
            block.push(INIT_PLUGIN_MULTISELECT_HINT.to_string());
        }
        InitSecondaryGroups::Minimal => {
            block.extend(init_plugin_bundled_rows_only(
                inventory,
                cursor,
                max_visible,
                &format_bundled,
            ));
        }
    }
    block
}

/// Renders one multi-select frame: the prompt, the three inventory groups
/// (with one `[ ]`/`[x]` row per bundled id and the `>` cursor marker), then
/// the key hint.
#[cfg(test)]
pub(crate) fn init_multiselect_block(
    inventory: &InitPluginInventory,
    cursor: usize,
    max_visible: usize,
    installed_cap: usize,
    selected: &[bool],
    color: bool,
) -> Vec<String> {
    init_multiselect_block_with_layout(
        inventory,
        cursor,
        max_visible,
        InitSecondaryGroups::Shown { installed_cap },
        selected,
        color,
    )
}

/// Selected ids in catalog order (empty when nothing is checked).
fn init_multiselect_selection(ids: &[String], selected: &[bool]) -> Vec<String> {
    ids.iter()
        .zip(selected)
        .filter(|(_, checked)| **checked)
        .map(|(id, _)| id.clone())
        .collect()
}

/// Runs the TTY bundled-plugin checkbox multi-select (#1913 follow-up).
///
/// Default selection is none (`[ ]` on every row). Keys:
/// - `Space` toggles the entry under the cursor.
/// - `j`/`Down` and `k`/`Up` move the cursor (wrapping); arrows carry any
///   modifiers and application-cursor variants via [`init_parse_escape_at`].
/// - `Enter` confirms and returns the checked ids in catalog order.
/// - `Esc` cancels the wizard, `Ctrl-D`/EOF aborts fail-closed; every other
///   byte is ignored, so a stray paste never changes the selection.
///
/// The cursor and toggles move only over [`InitPluginInventory::bundled`];
/// installed and network-only rows are informational and never selectable.
/// Ids come from the bundled catalog and are never fetched or validated
/// here (recording happens later in the dispatch), so the step stays
/// offline-safe. `inplace` repaints the frame in place (cursor-up plus
/// clear-line, cursor hidden while looping) for live TTYs; otherwise every
/// frame appends so headless output stays a plain transcript.
/// `wait_for_more` decides whether an `ESC`-led prefix has more bytes coming
/// (poll timeout on a TTY, EOF-terminated headlessly).
///
/// (Unix-dispatched plus headless-tested: non-Unix binaries only reach this
/// through tests, hence the dead-code allowance there.)
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn init_multiselect_key_loop(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    inventory: &InitPluginInventory,
    color: bool,
    inplace: bool,
    wait_for_more: &mut dyn FnMut(&mut dyn std::io::BufRead) -> bool,
) -> Result<Vec<String>, String> {
    init_multiselect_key_loop_impl(
        &mut InitKeySource::BufRead {
            input,
            wait_for_more,
        },
        output,
        inventory,
        &mut |inv| init_multiselect_layout(inv, inplace),
        color,
        inplace,
    )
}

/// [`init_multiselect_key_loop`] backed directly by the live Windows console
/// guard (bitty#3314).
#[cfg(windows)]
fn init_multiselect_key_loop_console(
    console: &mut bitty_winjob::PickerConsoleGuard,
    pending: &mut bitty_winjob::ConsoleInputQueue,
    output: &mut dyn std::io::Write,
    inventory: &InitPluginInventory,
    color: bool,
    inplace: bool,
) -> Result<Vec<String>, String> {
    init_multiselect_key_loop_impl(
        &mut InitKeySource::WindowsConsole {
            guard: console,
            pending,
        },
        output,
        inventory,
        &mut |inv| init_multiselect_layout(inv, inplace),
        color,
        inplace,
    )
}

/// [`init_multiselect_key_loop`] with an explicit bundled window bound.
#[cfg(test)]
pub(crate) fn init_multiselect_key_loop_with_max_visible(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    inventory: &InitPluginInventory,
    max_visible: usize,
    color: bool,
    inplace: bool,
    wait_for_more: &mut dyn FnMut(&mut dyn std::io::BufRead) -> bool,
) -> Result<Vec<String>, String> {
    init_multiselect_key_loop_impl(
        &mut InitKeySource::BufRead {
            input,
            wait_for_more,
        },
        output,
        inventory,
        &mut |_| {
            (
                max_visible,
                InitSecondaryGroups::Shown {
                    installed_cap: INIT_PLUGIN_INSTALLED_ROWS_MAX,
                },
                None,
            )
        },
        color,
        inplace,
    )
}

/// [`init_multiselect_key_loop`] driven by an injectable live viewport probe for
/// resize-during-navigation tests.
#[cfg(test)]
pub(crate) fn init_multiselect_key_loop_with_viewport(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    inventory: &InitPluginInventory,
    query_winsize: &mut dyn FnMut() -> Option<(u16, Option<u16>)>,
    color: bool,
    inplace: bool,
    wait_for_more: &mut dyn FnMut(&mut dyn std::io::BufRead) -> bool,
) -> Result<Vec<String>, String> {
    init_multiselect_key_loop_impl(
        &mut InitKeySource::BufRead {
            input,
            wait_for_more,
        },
        output,
        inventory,
        &mut |inv| match query_winsize() {
            Some((rows, cols)) => {
                let (max_visible, secondary) =
                    init_multiselect_layout_for_viewport(inv, rows, cols);
                (max_visible, secondary, cols)
            }
            None => (
                INIT_PICKER_DEFAULT_MAX_VISIBLE,
                InitSecondaryGroups::Shown {
                    installed_cap: INIT_PLUGIN_INSTALLED_ROWS_MAX,
                },
                None,
            ),
        },
        color,
        inplace,
    )
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
type InitMultiselectLayoutFn<'a> =
    &'a mut dyn FnMut(&InitPluginInventory) -> (usize, InitSecondaryGroups, Option<u16>);

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn init_multiselect_key_loop_impl(
    keys: &mut InitKeySource<'_>,
    output: &mut dyn std::io::Write,
    inventory: &InitPluginInventory,
    layout_for_frame: InitMultiselectLayoutFn<'_>,
    color: bool,
    inplace: bool,
) -> Result<Vec<String>, String> {
    let ids = &inventory.bundled;
    assert!(!ids.is_empty(), "plugin list must not be empty");
    let mut cursor = 0usize;
    let mut selected = vec![false; ids.len()];
    if inplace {
        let _ = write!(output, "\x1b[?25l");
    }
    let mut rendered: usize = 0;
    let result = loop {
        let (max_visible, secondary, cols) = layout_for_frame(inventory);
        let block = init_multiselect_block_with_layout(
            inventory,
            cursor,
            max_visible,
            secondary,
            &selected,
            color,
        );
        rendered = init_paint_inplace_frame(output, &block, inplace, rendered, cols);
        // One key: a lone byte, or an `ESC`-led burst.
        let Some(first) = keys.read_byte() else {
            break Err("bitty init: aborted (end of input)".to_string());
        };
        if first == 0x1b {
            let mut key = vec![0x1b];
            loop {
                if init_escape_burst_complete(&key) {
                    break;
                }
                if key.len() >= 64 {
                    break;
                }
                if !keys.wait_for_more() {
                    break;
                }
                match keys.read_byte() {
                    Some(next) => key.push(next),
                    None => break,
                }
            }
            if key == [0x1b] {
                break Err("bitty init: aborted (cancelled)".to_string());
            }
            let (action, consumed) = init_parse_escape_at(&key, 0);
            if consumed == key.len() {
                match action {
                    InitEscapeAction::Up => {
                        cursor = (cursor + ids.len() - 1) % ids.len();
                        continue;
                    }
                    InitEscapeAction::Down => {
                        cursor = (cursor + 1) % ids.len();
                        continue;
                    }
                    InitEscapeAction::Submit => {
                        break Ok(init_multiselect_selection(ids, &selected));
                    }
                    InitEscapeAction::InsertSpace => {
                        // Kitty `CSI 32 u` spells Space as an escape
                        // sequence; it toggles exactly like a raw `0x20`.
                        selected[cursor] = !selected[cursor];
                        continue;
                    }
                    _ => continue,
                }
            }
            continue;
        }
        match first {
            b'\r' | b'\n' => break Ok(init_multiselect_selection(ids, &selected)),
            0x03 => break Err("bitty init: aborted (cancelled)".to_string()),
            0x04 => break Err("bitty init: aborted (end of input)".to_string()),
            b' ' => selected[cursor] = !selected[cursor],
            b'j' | b'J' => cursor = (cursor + 1) % ids.len(),
            b'k' | b'K' => cursor = (cursor + ids.len() - 1) % ids.len(),
            _ => {}
        }
    };
    if inplace {
        if rendered > 0 {
            let _ = write!(output, "\x1b[{rendered}A\r\x1b[J");
        }
        let _ = write!(output, "\x1b[?25h");
        let _ = output.flush();
    }
    result
}

/// Asks one wizard step from a visible option list (phase 1 of #1806).
///
/// Renders `prompt` plus every entry with a visible cursor line and
/// selection marker (`>`; cyan when `color` allows). Interaction:
/// - `Up`/`Down` arrows (any modifiers, application-cursor variants) and
///   `j`/`k` move the cursor (wrapping) and re-render without consuming an
///   attempt.
/// - `Enter` (empty line) selects the cursor entry.
/// - When `numbered`, `1..=N` selects directly (the shell/close-confirm/
///   preset fast path the codebase already uses); otherwise numbers fall
///   through to `parse` as values so numeric answers like `10` keep their
///   meaning.
/// - Any other text is parsed as today (custom paths, names, numbers as
///   values), preserving each step parser, its retry messages, and the
///   [`INIT_MAX_ATTEMPTS`] bound (navigation never counts as an attempt).
/// - Piped/non-TTY fallback is the numbered/typed fast path itself: a single
///   line with a number, name, or value (or empty for the default) selects
///   in one read with no navigation required, so piped input behaves exactly
///   as before minus the new list rendering.
///
/// Line decoding, history recall for non-navigation input, and the
/// display-vs-submitted redraw ([`init_line_needs_redraw`]) behave as in
/// [`init_ask`]: `history` is appended on successful parses only.
///
/// `tty_interactive` selects single-keypress navigation (#2136): when true
/// and stdin is a Unix TTY, the step runs [`init_picker_key_loop`] under a
/// cbreak guard (no Enter needed to move); piped runs, failed raw setup,
/// and non-Unix setups keep the line loop byte-identical to before.
/// `preview` is the optional live preview hook (issue #2435), forwarded to
/// the key loop and also run by the line loop on every frame so headless
/// tests can prove cursor-driven preview without a TTY.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn init_ask_option<T>(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    prompt: &str,
    options: &[InitOptionItem],
    default_index: usize,
    color: bool,
    numbered: bool,
    parse: impl Fn(&str) -> Result<T, String>,
    history: &mut Vec<String>,
    tty_interactive: bool,
    preview: Option<InitPickerPreviewLine<'_>>,
) -> Result<T, String> {
    let mut session_input = InitSessionInput::new(input);
    init_ask_option_with_input(
        &mut session_input,
        output,
        prompt,
        options,
        default_index,
        color,
        numbered,
        parse,
        history,
        tty_interactive,
        preview,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn init_ask_option_with_input<T>(
    input: &mut InitSessionInput<'_>,
    output: &mut dyn std::io::Write,
    prompt: &str,
    options: &[InitOptionItem],
    default_index: usize,
    color: bool,
    numbered: bool,
    parse: impl Fn(&str) -> Result<T, String>,
    history: &mut Vec<String>,
    tty_interactive: bool,
    mut preview: Option<InitPickerPreviewLine<'_>>,
) -> Result<T, String> {
    assert!(!options.is_empty(), "option list must not be empty");
    // Single-keypress navigation when both ends are live TTYs (Unix raw mode
    // or the Windows console picker mode); every other setup keeps the line
    // loop byte-identical.
    #[cfg(unix)]
    if tty_interactive {
        if let Some(_raw) = init_raw_guard() {
            return init_picker_key_loop(
                input,
                output,
                prompt,
                options,
                default_index,
                color,
                numbered,
                parse,
                history,
                // `tty_interactive` implies stdout is a TTY (see the dispatch
                // in `run_init_subcommand_with_io`), so repaint in place.
                true,
                &mut |stdin_buf| init_stdin_poll_ready(stdin_buf, INIT_KEY_WAIT_MS),
                preview,
            );
        }
    }
    #[cfg(windows)]
    if tty_interactive {
        if let Some(mut raw) = init_raw_guard() {
            return init_picker_key_loop_console(
                &mut raw,
                &mut input.pending.0,
                output,
                prompt,
                options,
                default_index,
                color,
                numbered,
                parse,
                history,
                true,
                preview,
            );
        }
    }
    let _ = tty_interactive;
    let mut cursor = default_index.min(options.len() - 1);
    let mut failures: usize = 0;
    loop {
        // Same once-per-frame hook as the key loop (issue #2435): preview the
        // entry under the cursor before the frame is painted.
        let preview_line = match preview.as_mut() {
            Some(hook) => hook(&options[cursor]),
            None => None,
        };
        let _ = writeln!(output, "{prompt}");
        for (index, item) in options.iter().enumerate() {
            let selected = index == cursor;
            let marker = if selected {
                if color { "\u{1b}[36m>\u{1b}[0m" } else { ">" }
            } else {
                " "
            };
            let label = init_style_label(item, selected, color);
            if numbered {
                let _ = writeln!(output, "{marker} {}) {label}", index + 1);
            } else {
                let _ = writeln!(output, "{marker} {label}");
            }
        }
        if numbered {
            let _ = writeln!(
                output,
                "  (j/k or arrows move, Enter selects, number picks)"
            );
        } else {
            let _ = writeln!(
                output,
                "  (j/k or arrows move, Enter selects, or type a value)"
            );
        }
        if let Some(line) = preview_line.as_deref() {
            let _ = writeln!(output, "{line}");
        }
        let _ = output.flush();
        let (raw, line) = match init_read_line_with_history(input, history) {
            Some(pair) => pair,
            None => return Err("bitty init: aborted (end of input)".to_string()),
        };
        // Esc cancels the wizard: a bare `ESC` byte (pressed alone, then
        // Enter on a canonical TTY) aborts without writing anything, so the
        // caller restores the previous config. Arrow/kitty sequences still
        // navigate via `init_option_nav` below; only the lone byte cancels.
        if raw == [0x1b] {
            return Err("bitty init: aborted (cancelled)".to_string());
        }
        let trimmed = line.trim();
        if let Some(direction) = init_option_nav(&raw, trimmed) {
            match direction {
                InitOptionNav::Up => {
                    cursor = (cursor + options.len() - 1) % options.len();
                }
                InitOptionNav::Down => {
                    cursor = (cursor + 1) % options.len();
                }
            }
            continue;
        }
        if init_line_needs_redraw(&raw, &line)
            && (writeln!(output, "  (read as {line:?})").is_err() || output.flush().is_err())
        {
            return Err("bitty init: aborted (output error)".to_string());
        }
        let candidate: &str = if trimmed.is_empty() {
            &options[cursor].value_text
        } else if numbered {
            match trimmed.parse::<usize>() {
                Ok(number) if number >= 1 && number <= options.len() => {
                    &options[number - 1].value_text
                }
                _ => trimmed,
            }
        } else {
            trimmed
        };
        match parse(candidate) {
            Ok(value) => {
                if !line.is_empty() {
                    history.push(line);
                }
                return Ok(value);
            }
            Err(err) => {
                failures += 1;
                let _ = writeln!(
                    output,
                    "  ({err} — try again [{failures}/{INIT_MAX_ATTEMPTS}])"
                );
                if failures >= INIT_MAX_ATTEMPTS {
                    return Err(format!(
                        "bitty init: aborted (too many invalid answers, limit {INIT_MAX_ATTEMPTS})"
                    ));
                }
            }
        }
    }
}

/// Live preview overlay for the init wizard (phase 2 of #1806, seeded p3 CTX-1071,
/// per-step live hot-update p4 CTX-1119 DEC-0108).
///
/// Holds the exact previous effective config (`baseline`, never mutated)
/// plus the preview overlay (`current`) the wizard updates after every
/// successful prompt. The user config file is never touched until confirm:
/// selections apply to the preview session in memory only, so a crash
/// mid-wizard leaves no partial file behind and cancel/EOF rollback is a
/// trivial discard (`current` dropped, `baseline` kept).
///
/// Only wizard keys are overlaid (theme, font family/size, decoration
/// geometry, shell, scrollback, close-confirm, key preset); every other
/// field is cloned from `baseline` untouched. Of those, the `Live` subset
/// (`appearance.theme`, `font.family`/`font.size`, `decoration.*`,
/// `keymaps` — see `bitty-config::ReloadClass` and the `runtime_adopts`
/// list in `crate::config_reload`) is validated per step through the reload
/// `apply_live` path against a wizard-owned headless `Runtime`
/// ([`init_preview_push_live`]: fail-soft validation and producer state with
/// no visible effect on its own); the user-visible preview is the per-step
/// stdout echo from [`init_emit_preview_echo`], which renders the running
/// overlay appearance in the running preview theme, plus the theme step's
/// per-frame chrome strip ([`InitThemePreview`], issue #2435) that previews the
/// entry under the cursor before Enter and never commits a snapshot. The
/// restart-required
/// remainder (`terminal.shell`, `terminal.scrollback`, `close_confirm`) is
/// staged in the same overlay and takes effect on confirm/next start. TTY
/// seeds `baseline` from the loaded effective config via
/// [`init_preview_baseline`] (`CLI > file > profile > defaults`; empty layers
/// stay on the shipped `fallback_builtin` headless/test default). `bitty
/// init` stays a standalone pre-`Runtime` subcommand with its line-prompt
/// flow (no fullscreen TUI library): the wizard builds its own headless
/// preview `Runtime` from the baseline when [`init_live_preview_enabled`]
/// holds and pushes `current` per step as non-persistent producer state (no
/// file write until confirm, no new process or env authority, fail-soft
/// otherwise). Esc rollback restores the baseline both in memory (`rollback`,
/// plus a baseline push into the headless session) and on screen (the echo
/// simply stops; see [`run_init_interactive_with_preview`]).
///
/// `snapshots` records one `current` clone per successful prompted step
/// (skipped override steps apply silently first), so headless tests prove
/// mid-wizard preview without a TTY. `None` (no preview) is the
/// piped/non-TTY path: nothing to see, values still land on confirm.
/// Reuses the existing `color` convention; no new flags or env.
#[derive(Debug, Clone)]
pub(crate) struct InitPreview {
    /// Exact previous effective config; never mutated after construction.
    baseline: bitty_config::EffectiveConfig,
    /// Preview overlay: `baseline` plus every answered wizard key so far.
    current: bitty_config::EffectiveConfig,
    /// One `current` clone per successful prompted step, in prompt order.
    snapshots: Vec<bitty_config::EffectiveConfig>,
    /// False for piped/non-TTY: every apply/rollback is a no-op.
    enabled: bool,
}

impl InitPreview {
    /// Disabled preview (piped/non-TTY): applies and rollbacks do nothing,
    /// snapshots stay empty, and no file is ever touched.
    /// (Test-only today: production passes `None` for the no-preview path.)
    #[allow(dead_code)]
    pub(crate) fn disabled() -> Self {
        let baseline = bitty_config::fallback_builtin();
        Self {
            current: baseline.clone(),
            baseline,
            snapshots: Vec::new(),
            enabled: false,
        }
    }

    /// Enabled preview seeded from the exact previous effective config.
    /// Tests inject `fallback_builtin` (or a tweaked clone); production TTY
    /// seeds via [`init_preview_baseline`] (loaded effective when present,
    /// else `fallback_builtin`).
    pub(crate) fn enabled(baseline: bitty_config::EffectiveConfig) -> Self {
        Self {
            current: baseline.clone(),
            baseline,
            snapshots: Vec::new(),
            enabled: true,
        }
    }

    /// The exact previous effective config (rollback target).
    /// (Headless-proof accessor; the headed adopter reads `current`.)
    #[allow(dead_code)]
    pub(crate) fn baseline(&self) -> &bitty_config::EffectiveConfig {
        &self.baseline
    }

    /// The current preview overlay.
    #[allow(dead_code)]
    pub(crate) fn current(&self) -> &bitty_config::EffectiveConfig {
        &self.current
    }

    /// One snapshot per successful prompted step, in prompt order.
    #[allow(dead_code)]
    pub(crate) fn snapshots(&self) -> &[bitty_config::EffectiveConfig] {
        &self.snapshots
    }

    /// Discard the overlay and restore the exact previous config.
    /// Cancel/EOF paths call this before propagating the abort; the user
    /// file was never written, so restoration is total by construction.
    pub(crate) fn rollback(&mut self) {
        if self.enabled {
            self.current = self.baseline.clone();
        }
    }

    /// Record the current overlay after one successful prompted step.
    fn commit_step(&mut self) {
        if self.enabled {
            self.snapshots.push(self.current.clone());
        }
    }

    /// Seed skipped (value-flag) steps silently: no snapshots, so snapshot
    /// count always equals the prompted-step count.
    pub(crate) fn apply_overrides_silent(&mut self, overrides: &InitOverrides) {
        if !self.enabled {
            return;
        }
        if let Some(theme) = &overrides.theme {
            self.current.appearance.theme = Some(theme.clone());
        }
        if let Some(family) = &overrides.font_family {
            self.current.font.family.clone_from(family);
        }
        if let Some(size) = overrides.font_size {
            self.current.font.size = size;
        }
        if let Some(value) = overrides.gaps_in {
            self.current.decoration.gaps_in = value;
        }
        if let Some(value) = overrides.gaps_out {
            self.current.decoration.gaps_out = value;
        }
        if let Some(value) = overrides.border {
            self.current.decoration.border = value;
        }
        if let Some(value) = overrides.radius {
            self.current.decoration.radius = value;
        }
        if let Some(value) = overrides.scrollback {
            self.current.terminal.scrollback = value;
        }
        if let Some(mode) = overrides.close_confirm {
            self.current.close_confirm = mode;
        }
    }

    pub(crate) fn apply_shell(&mut self, shell: Option<&str>) {
        if !self.enabled {
            return;
        }
        self.current.terminal.shell = shell.map(str::to_string);
        self.commit_step();
    }

    pub(crate) fn apply_theme(&mut self, theme: &str) {
        if !self.enabled {
            return;
        }
        self.current.appearance.theme = Some(theme.to_string());
        self.commit_step();
    }

    /// Overlay one candidate theme as a non-persistent preview (issue #2435).
    ///
    /// Unlike [`Self::apply_theme`] this records NO step snapshot: the theme
    /// step is not answered until Enter, so cursor movement must never look
    /// like a completed step (the snapshot count has to keep equalling the
    /// prompted-step count). Nothing is persisted; the overlay is discarded
    /// by [`Self::rollback`] like every other preview value. Returns whether
    /// the overlay changed (`false` for a disabled preview or the already
    /// previewed theme), so callers only push real changes to the live
    /// session and a held key or a repaint costs no palette work.
    pub(crate) fn preview_theme(&mut self, theme: &str) -> bool {
        if !self.enabled {
            return false;
        }
        if self.current.appearance.theme.as_deref() == Some(theme) {
            return false;
        }
        self.current.appearance.theme = Some(theme.to_string());
        true
    }

    pub(crate) fn apply_font_family(&mut self, family: &str) {
        if !self.enabled {
            return;
        }
        self.current.font.family = family.to_string();
        self.commit_step();
    }

    pub(crate) fn apply_font_size(&mut self, size: f32) {
        if !self.enabled {
            return;
        }
        self.current.font.size = size;
        self.commit_step();
    }

    pub(crate) fn apply_gaps_in(&mut self, value: u32) {
        if !self.enabled {
            return;
        }
        self.current.decoration.gaps_in = value;
        self.commit_step();
    }

    pub(crate) fn apply_gaps_out(&mut self, value: u32) {
        if !self.enabled {
            return;
        }
        self.current.decoration.gaps_out = value;
        self.commit_step();
    }

    pub(crate) fn apply_border(&mut self, value: u32) {
        if !self.enabled {
            return;
        }
        self.current.decoration.border = value;
        self.commit_step();
    }

    pub(crate) fn apply_radius(&mut self, value: u32) {
        if !self.enabled {
            return;
        }
        self.current.decoration.radius = value;
        self.commit_step();
    }

    pub(crate) fn apply_scrollback(&mut self, value: u32) {
        if !self.enabled {
            return;
        }
        self.current.terminal.scrollback = value;
        self.commit_step();
    }

    pub(crate) fn apply_close_confirm(&mut self, mode: bitty_config::CloseConfirm) {
        if !self.enabled {
            return;
        }
        self.current.close_confirm = mode;
        self.commit_step();
    }

    /// Preview the keybinding preset: `Default` keeps the implicit shipped
    /// map (`keymaps` empty); `Vim` stages the explicit shipped map (built
    /// FROM `DEFAULT_KEYMAPS`, never copied) the confirm file write pins.
    pub(crate) fn apply_key_preset(&mut self, preset: InitKeyPreset) {
        if !self.enabled {
            return;
        }
        match preset {
            InitKeyPreset::Default => self.current.keymaps.clear(),
            InitKeyPreset::Vim => {
                self.current.keymaps = bitty_config::keymap::DEFAULT_KEYMAPS
                    .iter()
                    .map(|(chord, action)| bitty_config::KeymapEntry {
                        chord: (*chord).to_string(),
                        action: (*action).to_string(),
                        context: String::from("global"),
                    })
                    .collect();
            }
        }
        self.commit_step();
    }

    /// Whether live pushes apply (false for the piped/non-TTY path).
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }
}

/// Whether the wizard maintains a live preview `Runtime` (p4 of #1806,
/// CTX-1119 DEC-0108; stdout gate for the cursor theme preview, #2435).
///
/// Pure over `args`, `env`, and the caller's stdout-TTY decision, so headless
/// tests assert the gate without a TTY or a display. True only for the
/// interactive line-prompt wizard (`stdin_is_tty` and `stdout_is_tty` without
/// `--yes`) outside the machine flows: `--safe` stays on the built-in safe
/// config, `--headless`/`--test-mode` stay on the headless smoke, and
/// piped/non-TTY keeps the in-memory overlay only. When false the wizard
/// behaves exactly as p1-p3 (in-memory overlay, file write on confirm,
/// in-memory rollback); when true the caller builds a wizard-owned preview
/// `Runtime` and pushes per step (see [`init_preview_push_live`]), fail-soft on
/// any construction or adoption error. No new flags, no new env, no new
/// process authority.
pub(crate) fn init_live_preview_enabled(
    args: &Args,
    env: &InitEnv<'_>,
    stdout_is_tty: bool,
) -> bool {
    env.stdin_is_tty
        && stdout_is_tty
        && !args.init_yes
        && !args.safe
        && !args.headless
        && !args.test_mode
}

/// Push the preview overlay through the existing reload path (p4 of #1806,
/// CTX-1119 DEC-0108 shape a, rescoped by DEC-0109).
///
/// Calls `config_reload::apply_live` with `preview.current()` (runtime half
/// validates theme, font, decoration; the app half is stashed for a future
/// headed owner via `TerminalApp::adopt_live_config`) and returns the
/// stashed `AppAdoption`, or `None` when preview is disabled or the adoption
/// failed. Headless validation and producer state only: the session has no
/// window and is never presented, so this has no visible effect on its own —
/// the user-visible preview is the stdout echo from
/// [`init_emit_preview_echo`]. Fail-soft by construction: any `apply_live`
/// error is discarded via `ok`, so a live rejection can never abort the
/// wizard — the in-memory overlay stays the commit truth and the file write
/// on confirm stays the sole persistence. Never writes the user file, never
/// spawns a shell, never touches the session store.
///
/// The caller pushes after every successful prompted step (plus once after
/// the silent override seeding) and pushes the baseline again after an
/// in-memory `rollback` on cancel/EOF, so the headless session ends on the
/// prior state as well as the overlay.
pub(crate) fn init_preview_push_live(
    runtime: &mut bitty_runtime::Runtime,
    preview: &InitPreview,
) -> Option<crate::config_reload::AppAdoption> {
    if !preview.is_enabled() {
        return None;
    }
    crate::config_reload::apply_live(runtime, preview.current()).ok()?;
    crate::config_reload::take_app_adoption()
}

/// Build the wizard-owned preview `Runtime` from the seeded baseline.
///
/// Uses the same mapping plus constructor as startup
/// (`runtime_config_from_effective_for` with `startup_prefer_light` plus
/// `Runtime::new`), so the preview computes the presentation values a fresh
/// launch would compute. Fail-soft: `None` on any mapping or construction
/// error, in which case the wizard continues with the in-memory overlay only.
/// No new process or env authority beyond the existing startup path; the
/// preview never spawns shells and never writes the user file. The session
/// stays headless (no window, no tick, no present): it validates Live
/// adoption and stages producer state, while the user-visible preview is the
/// stdout echo from [`init_emit_preview_echo`].
fn init_preview_runtime(
    baseline: &bitty_config::EffectiveConfig,
) -> Option<bitty_runtime::Runtime> {
    let cfg = crate::config_cli::runtime_config_from_effective_for(
        baseline,
        crate::config_cli::startup_prefer_light(),
    )
    .ok()?;
    bitty_runtime::Runtime::new(cfg).ok()
}

/// One-line running appearance preview printed after each wizard step (p4 of
/// #1806, CTX-1119 DEC-0109, CodeRabbit 1931 verdict B).
///
/// The `bitty init` process owns no window: the outer terminal renders every
/// visible pixel, so this stdout line is the user-visible half of the live
/// preview. It summarizes the running overlay appearance (theme, font
/// family/size, decoration geometry) and is styled in the running preview
/// theme through the existing option-list convention
/// ([`init_style_label`]: truecolor foreground on background when `color`
/// allows, plain otherwise). Print-only and fail-soft: write errors are
/// ignored, the overlay stays the commit truth, and the user file is never
/// touched. Gated on an enabled preview; a disabled preview prints nothing.
/// Styling resolves with `resolve_theme_with_status` (no stderr), so an
/// unknown seeded theme still echoes its stored name in default colors.
fn init_char_display_width(ch: char) -> usize {
    if ch.is_control() {
        0
    } else {
        usize::from(bitty_term_state::char_cell_width(ch))
    }
}

/// Terminal cell width for an unstyled single-line string computed via Core's
/// UCD `East_Asian_Width` + zero-width tables (`bitty_term_state::char_cell_width`).
pub(crate) fn init_display_width(text: &str) -> usize {
    text.chars().map(init_char_display_width).sum()
}

/// Calls `visit` with the cell width of every printable glyph in `text`,
/// skipping ANSI CSI escape sequences (`\x1b[...<final byte>`).
fn init_for_each_visible_width(text: &str, mut visit: impl FnMut(usize)) {
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for seq in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&seq) {
                        break;
                    }
                }
            }
            continue;
        }
        visit(init_char_display_width(ch));
    }
}

/// Terminal cell width of a single line after stripping ANSI CSI escape
/// sequences (`\x1b[...<final byte>`).
pub(crate) fn init_visible_display_width(text: &str) -> usize {
    let mut width = 0usize;
    init_for_each_visible_width(text, |glyph| width = width.saturating_add(glyph));
    width
}

/// Number of physical terminal rows occupied by `line` at `cols` columns.
///
/// Simulates the greedy deferred wrap a VT performs: cells accumulate on the
/// current row, and a glyph that does not fit the remaining cells starts the
/// next row, so a two-cell East Asian glyph never straddles the right edge and
/// leaves the leftover cell blank. Combining marks and ANSI styling take no
/// cells. Empty, styling-only and `cols`-less lines occupy one row.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn init_line_physical_rows(line: &str, cols: Option<u16>) -> usize {
    let Some(cols) = cols.map(usize::from).filter(|&c| c > 0) else {
        return 1;
    };
    let mut wraps = 0usize;
    let mut used = 0usize;
    let mut painted = false;
    init_for_each_visible_width(line, |glyph| {
        if glyph == 0 {
            return;
        }
        painted = true;
        if used > 0 && used + glyph > cols {
            wraps += 1;
            used = 0;
        }
        // A glyph wider than the whole terminal still occupies one row; clamp
        // so the following glyph opens the next one.
        used = (used + glyph).min(cols);
    });
    if painted { wraps + 1 } else { 1 }
}

/// Total physical terminal rows occupied by a block of lines at `cols` columns.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn init_frame_physical_rows(block: &[String], cols: Option<u16>) -> usize {
    block
        .iter()
        .map(|line| init_line_physical_rows(line, cols))
        .sum()
}

/// Constrains an unstyled preview line to `max_cols.saturating_sub(1)`
/// terminal cells when `max_cols` is known, appending `...` on truncation so
/// the live status preview stays on one physical row whenever the terminal is
/// reasonably wide.
pub(crate) fn init_fit_preview_line(line: &str, max_cols: Option<usize>) -> String {
    let Some(cols) = max_cols.filter(|&cols| cols > 1) else {
        return line.to_string();
    };
    let budget = cols - 1;
    if init_display_width(line) <= budget {
        return line.to_string();
    }
    if budget <= 3 {
        return line.chars().take(budget).collect();
    }
    let prefix_budget = budget - 3;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in line.chars() {
        let ch_width = init_char_display_width(ch);
        if used + ch_width > prefix_budget {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push_str("...");
    out
}

fn init_terminal_columns() -> Option<usize> {
    #[cfg(unix)]
    {
        let winsize = rustix::termios::tcgetwinsize(std::io::stdout())
            .or_else(|_| rustix::termios::tcgetwinsize(std::io::stdin()));
        if let Ok(ws) = winsize {
            if ws.ws_col > 0 {
                return Some(ws.ws_col as usize);
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some((_, cols)) = bitty_winjob::viewport_size() {
            return Some(usize::from(cols));
        }
    }
    None
}

fn init_format_preview_echo_for_cols(
    preview: &InitPreview,
    color: bool,
    max_cols: Option<usize>,
) -> Option<(String, usize)> {
    if !preview.is_enabled() {
        return None;
    }
    let current = preview.current();
    let (resolved, _) =
        bitty_config::theme::resolve_theme_with_status(current.appearance.theme.as_deref());
    let size_text = if current.font.size.fract() == 0.0 {
        format!("{}", current.font.size as u32)
    } else {
        format!("{}", current.font.size)
    };
    let raw_line = format!(
        "  (preview: theme={:?}, font={:?} {}pt, gaps {}/{}, border {}, radius {})",
        current.appearance.theme.as_deref().unwrap_or("default"),
        current.font.family,
        size_text,
        current.decoration.gaps_in,
        current.decoration.gaps_out,
        current.decoration.border,
        current.decoration.radius,
    );
    let fitted = init_fit_preview_line(&raw_line, max_cols);
    let physical_rows = match max_cols.filter(|&cols| cols > 0) {
        Some(cols) => init_display_width(&fitted).max(1).div_ceil(cols),
        None => 1,
    };
    let item = InitOptionItem {
        label: fitted,
        value_text: String::new(),
        style_fg: Some(resolved.foreground),
        style_bg: Some(resolved.background),
    };
    Some((init_style_label(&item, false, color), physical_rows))
}

fn init_format_preview_echo(preview: &InitPreview, color: bool) -> Option<String> {
    init_format_preview_echo_for_cols(preview, color, None).map(|(styled, _)| styled)
}

fn init_emit_preview_echo(output: &mut dyn std::io::Write, preview: &InitPreview, color: bool) {
    if let Some(styled) = init_format_preview_echo(preview, color) {
        let _ = writeln!(output, "{styled}");
    }
}

pub(crate) fn init_emit_step_preview_echo_for_cols(
    output: &mut dyn std::io::Write,
    preview: &InitPreview,
    color: bool,
    inplace_steps: bool,
    prev_preview_rows: &mut usize,
    max_cols: Option<usize>,
) {
    if !inplace_steps {
        init_emit_preview_echo(output, preview, color);
        return;
    }
    let Some((styled, rows)) = init_format_preview_echo_for_cols(preview, color, max_cols) else {
        return;
    };
    if *prev_preview_rows > 0 {
        let _ = write!(
            output,
            "\x1b[{rows}A\r\x1b[J{styled}\n",
            rows = *prev_preview_rows
        );
    } else {
        let _ = write!(output, "\r\x1b[K{styled}\n");
    }
    *prev_preview_rows = rows;
    let _ = output.flush();
}

fn init_emit_step_preview_echo(
    output: &mut dyn std::io::Write,
    preview: &InitPreview,
    color: bool,
    inplace_steps: bool,
    prev_preview_rows: &mut usize,
) {
    init_emit_step_preview_echo_for_cols(
        output,
        preview,
        color,
        inplace_steps,
        prev_preview_rows,
        init_terminal_columns(),
    );
}

/// Push only the theme half of the preview overlay through the live-adopt
/// setter that `theme.set`, live config reload, and `ThemeChanged` all share
/// (issue #2435).
///
/// [`init_preview_push_live`] drives the full presentation sweep (decoration,
/// backgrounds, chrome style, font atlas, padding, opacity). A cursor move
/// only changes the theme, so the theme step instead resolves the same palette
/// the reload mapping resolves
/// ([`EffectiveConfig::effective_theme_for`](bitty_config::EffectiveConfig::effective_theme_for)
/// plus [`bitty_runtime::ThemePalette::from_theme`]) and installs it through
/// [`bitty_runtime::Runtime::set_theme_palette`] — the one setter every theme
/// pipeline ends in, including the existing OSC 4/10/11/12 override
/// preservation and idempotent no-op for an unchanged palette. Per-frame cost
/// is one preset resolve plus a palette compare, never a font/atlas rebuild,
/// so a cursor move stays inside one frame budget.
///
/// Never writes the user file, never touches the session store, and is a
/// no-op (`false`) for a disabled preview. Returns whether the installed
/// palette changed.
pub(crate) fn init_preview_push_theme_live(
    runtime: &mut bitty_runtime::Runtime,
    preview: &InitPreview,
) -> bool {
    if !preview.is_enabled() {
        return false;
    }
    let prefer_light = crate::config_cli::startup_prefer_light();
    let theme = preview.current().effective_theme_for(prefer_light);
    let before = runtime.config().theme;
    runtime.set_theme_palette(bitty_runtime::ThemePalette::from_theme(&theme));
    runtime.config().theme != before
}

/// Non-persistent live preview for the `bitty init` theme step (issue #2435).
///
/// The theme picker calls [`Self::frame`] once per rendered frame with the
/// entry under the cursor. A valid candidate is overlaid on [`InitPreview`]
/// without a step snapshot ([`InitPreview::preview_theme`]) and pushed through
/// [`init_preview_push_theme_live`], so moving the cursor hot-updates the
/// wizard-owned preview session through the same pipeline as `theme.set` /
/// `ThemeChanged` before Enter. Nothing is persisted: the config/profile files
/// are only written by the confirm path after every step, and Esc/cancel rolls
/// the overlay back to the baseline.
///
/// An unresolvable candidate leaves the previous theme in place (no runtime
/// mutation, no panic); Enter's parser still shows the existing retry
/// diagnostic. The renderer is the existing option-list truecolor convention
/// ([`init_theme_preview_strip`]), not a second drawing path.
pub(crate) struct InitThemePreview<'a> {
    /// Wizard overlay updated per frame (never snapshotted by a cursor move).
    preview: &'a mut InitPreview,
    /// Wizard-owned headless preview session, if the live gate allowed one.
    live: Option<&'a mut bitty_runtime::Runtime>,
}

impl<'a> InitThemePreview<'a> {
    /// Builds the step preview over an enabled wizard overlay.
    pub(crate) fn new(
        preview: &'a mut InitPreview,
        live: Option<&'a mut bitty_runtime::Runtime>,
    ) -> Self {
        Self { preview, live }
    }

    /// Applies the candidate under the cursor and returns one themed chrome
    /// strip for the frame, or `None` when ANSI styling is disabled
    /// (piped/`NO_COLOR`/`TERM=dumb`) so plain output stays byte-identical.
    ///
    /// The strip always resolves from the overlay (the candidate just
    /// installed, or the previous theme when the candidate was invalid), so
    /// the painted colors and the installed palette can never disagree. It is
    /// also always present when `color` is true, which keeps the frame height
    /// constant for in-place repaints.
    pub(crate) fn frame(&mut self, item: &InitOptionItem, color: bool) -> Option<String> {
        if let Ok(theme) = init_parse_theme_answer(&item.value_text) {
            let changed = self.preview.preview_theme(&theme);
            if changed {
                if let Some(runtime) = self.live.as_deref_mut() {
                    let _ = init_preview_push_theme_live(runtime, self.preview);
                }
            }
        }
        let prefer_light = crate::config_cli::startup_prefer_light();
        let resolved = self.preview.current().effective_theme_for(prefer_light);
        color.then(|| init_theme_preview_strip(&resolved))
    }
}

/// One ANSI chrome strip for the theme picker preview (issue #2435).
///
/// Painted entirely from the resolved [`bitty_config::theme::Theme`] the
/// palette install uses ([`InitThemePreview::frame`]): the theme background
/// and foreground fill the bar, the 16 ANSI entries are the background swatch
/// row, and the cursor, selection, focused-border, and idle-border roles lead
/// with a foreground block, so the user sees the candidate chrome before
/// committing. Fixed width (no terminal-size query) keeps in-place repaints
/// aligned and the wizard deterministic. Callers gate on `color`; plain
/// output never sees it.
fn init_theme_preview_strip(theme: &bitty_config::theme::Theme) -> String {
    let [bg_r, bg_g, bg_b] = theme.background;
    let [fg_r, fg_g, fg_b] = theme.foreground;
    let mut strip = String::with_capacity(256);
    strip.push_str(&format!(
        "\u{1b}[48;2;{bg_r};{bg_g};{bg_b}m\u{1b}[38;2;{fg_r};{fg_g};{fg_b}m  preview "
    ));
    for [r, g, b] in theme.ansi {
        // One background-painted cell per ANSI entry: a 16-swatch row.
        strip.push_str(&format!("\u{1b}[48;2;{r};{g};{b}m "));
    }
    for [r, g, b] in [
        theme.cursor,
        theme.selection,
        [
            theme.border_focused.0[0],
            theme.border_focused.0[1],
            theme.border_focused.0[2],
        ],
        [
            theme.border_idle.0[0],
            theme.border_idle.0[1],
            theme.border_idle.0[2],
        ],
    ] {
        // Role blocks stay on the theme background, so each one shows the
        // exact role color the candidate installs.
        strip.push_str(&format!("\u{1b}[38;2;{r};{g};{b}m\u{2588}"));
    }
    strip.push_str(&format!(" {}\u{1b}[0m", theme.name));
    strip
}

/// Runs the interactive wizard: shell / theme / font
/// (family, size) / decoration (gaps_in, gaps_out, border, radius) /
/// scrollback / close-confirm / keybinding-preset picks. Pure over injected
/// `input`, `output`, `shell_env`, `shell_exists`,
/// `overrides`, and `color`, so the whole flow is headless-testable with
/// piped stdin.
///
/// A step answered by a value flag ([`InitOverrides`]) is skipped entirely
/// (no prompt, no stdin read); the remaining steps prompt from a navigable
/// option list (phase 1 of #1806) with their shipped default and reprompt
/// fail-closed on invalid input.
///
/// Live preview (phase 2 of #1806, per-step live p4 CTX-1119, stdout echo
/// DEC-0109): when `preview` is `Some`, each answered step overlays its value
/// onto the preview's in-memory config (no file writes), prints the running
/// appearance preview via [`init_emit_preview_echo`] (the user-visible half),
/// and, when `live` is `Some`, pushes the overlay through
/// [`init_preview_push_live`] as headless validation/producer state (no
/// visible effect on its own); cancel/EOF discards the overlay, restores the
/// baseline in memory via `rollback`, and pushes the baseline into the
/// headless session again (see [`InitPreview`]). The theme step additionally
/// previews the entry under the cursor on every frame through
/// [`InitThemePreview`] (issue #2435) — before Enter, without a step snapshot.
/// `None` preview disables overlay and echo (piped/non-TTY); `None` live keeps
/// the in-memory overlay plus echo only (headless, safe, piped, or construction
/// failed — fail-soft).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_init_interactive_with_preview(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    shell_env: Option<&str>,
    shell_exists: &dyn Fn(&str) -> bool,
    overrides: &InitOverrides,
    color: bool,
    preview: Option<&mut InitPreview>,
    live: Option<&mut bitty_runtime::Runtime>,
    tty_interactive: bool,
) -> Result<InitAnswers, String> {
    let mut session_input = InitSessionInput::new(input);
    run_init_interactive_with_preview_session(
        &mut session_input,
        output,
        shell_env,
        shell_exists,
        overrides,
        color,
        preview,
        live,
        tty_interactive,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_init_interactive_with_preview_session(
    input: &mut InitSessionInput<'_>,
    output: &mut dyn std::io::Write,
    shell_env: Option<&str>,
    shell_exists: &dyn Fn(&str) -> bool,
    overrides: &InitOverrides,
    color: bool,
    preview: Option<&mut InitPreview>,
    live: Option<&mut bitty_runtime::Runtime>,
    tty_interactive: bool,
) -> Result<InitAnswers, String> {
    // Rollback guard: any abort below restores the exact previous config
    // before the error propagates, so Esc/cancel/EOF can never leave a
    // partial overlay behind (the user file was never written either). The
    // baseline push after the in-memory rollback returns the headless
    // session to the prior state on the same fail-soft path as the per-step
    // pushes; on screen the echo simply stops with the abort message.
    let mut preview = preview;
    let mut live = live;
    // Reborrow the inner `&mut` for the callee; a plain move would lose
    // the rollback handle below.
    #[allow(clippy::needless_option_as_deref)]
    let inner_preview = preview.as_deref_mut();
    #[allow(clippy::needless_option_as_deref)]
    let inner_live = live.as_deref_mut();
    let result = run_init_interactive_impl(
        input,
        output,
        shell_env,
        shell_exists,
        overrides,
        color,
        inner_preview,
        inner_live,
        tty_interactive,
    );
    if result.is_err() {
        if let Some(active) = preview.as_mut() {
            active.rollback();
            if let Some(runtime) = live.as_mut() {
                let _ = init_preview_push_live(runtime, active);
            }
        }
    }
    result
}

/// [`run_init_interactive_with_preview`] without preview (existing
/// piped/plain callers and the output-error contract).
/// Retained for the no-preview contract; the TTY dispatch now previews
/// through [`run_init_interactive_with_preview`].
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_init_interactive(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    shell_env: Option<&str>,
    shell_exists: &dyn Fn(&str) -> bool,
    overrides: &InitOverrides,
    color: bool,
    tty_interactive: bool,
) -> Result<InitAnswers, String> {
    run_init_interactive_with_preview(
        input,
        output,
        shell_env,
        shell_exists,
        overrides,
        color,
        None,
        None,
        tty_interactive,
    )
}

/// Wizard body shared by [`run_init_interactive`] and
/// [`run_init_interactive_with_preview`]; `preview` overlays each answered
/// step in memory, prints the running appearance echo, and `live` pushes each
/// overlay through headless validation (see [`InitPreview`],
/// [`init_emit_preview_echo`], and [`init_preview_push_live`]).
#[allow(clippy::too_many_arguments)]
fn run_init_interactive_impl(
    input: &mut InitSessionInput<'_>,
    output: &mut dyn std::io::Write,
    shell_env: Option<&str>,
    shell_exists: &dyn Fn(&str) -> bool,
    overrides: &InitOverrides,
    color: bool,
    mut preview: Option<&mut InitPreview>,
    mut live: Option<&mut bitty_runtime::Runtime>,
    tty_interactive: bool,
) -> Result<InitAnswers, String> {
    let _ = writeln!(
        output,
        "Welcome to bitty! This wizard writes a bitty profile \
         (profiles/default.lua for a bare init). (Enter takes the default.)"
    );
    let candidates = init_shell_candidates(shell_env, shell_exists);
    // Per-run recall for line editing: previous successful answers in this
    // wizard invocation (failed attempts never pollute it). Pure Up/Down
    // now moves the option cursor; typed text plus Up still recalls history
    // through the shared decoder.
    let mut history: Vec<String> = Vec::new();
    // Seed skipped (value-flag) steps silently so the overlay already
    // carries them; prompted steps append one snapshot each below. The live
    // push after seeding carries the skipped values into the preview session
    // before the first prompt, fail-soft when no live session exists.
    if let Some(active) = preview.as_mut() {
        active.apply_overrides_silent(overrides);
    }
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    #[cfg(unix)]
    let inplace_steps = tty_interactive && nix::sys::termios::tcgetattr(std::io::stdin()).is_ok();
    // A live Windows console is exactly `tty_interactive`: the dispatch sets
    // it only when stdin and stdout are terminals (`IsTerminal` on Windows is
    // true for console handles). The in-place echo repaints outside any picker,
    // so VT output is held for the whole wizard by its own guard and restored
    // on every exit path.
    #[cfg(windows)]
    let inplace_steps = tty_interactive && bitty_winjob::is_console_input();
    #[cfg(windows)]
    let _vt_output = if inplace_steps {
        bitty_winjob::enter_vt_output().ok()
    } else {
        None
    };
    #[cfg(not(any(unix, windows)))]
    let inplace_steps = false;
    let mut preview_rows: usize = 0;
    if !inplace_steps {
        let _ = writeln!(output, "\nShell:");
    }
    let shell_options: Vec<InitOptionItem> = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| InitOptionItem {
            label: if index == 0 {
                format!("{candidate} (default)")
            } else {
                candidate.clone()
            },
            value_text: candidate.clone(),
            style_fg: None,
            style_bg: None,
        })
        .collect();
    let shell = init_ask_option_with_input(
        input,
        output,
        "Shell [Enter for default, number, or custom path]:",
        &shell_options,
        0,
        color,
        true,
        |line| init_parse_shell_answer(line, &candidates),
        &mut history,
        tty_interactive,
        None,
    )?;
    if let Some(active) = preview.as_mut() {
        active.apply_shell(shell.as_deref());
    };
    // Per-step preview: push the overlay through the headless reload path
    // (fail-soft validation/producer with no visible effect on its own) and
    // echo the running appearance preview to stdout (the user-visible half).
    // The shell itself is restart-required and stays staged for confirm.
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    let theme = match &overrides.theme {
        Some(theme) => theme.clone(),
        None => {
            let presets = bitty_config::theme::list_presets();
            let theme_options: Vec<InitOptionItem> = presets
                .iter()
                .enumerate()
                .map(|(index, preset)| {
                    let label = if index == 0 {
                        format!(
                            "{} ({}, default)",
                            preset.name,
                            bitty_config::theme::DARK_THEME_ALIAS
                        )
                    } else if preset.aliases.is_empty() {
                        preset.name.to_string()
                    } else {
                        format!("{} ({})", preset.name, preset.aliases.join(","))
                    };
                    // The default entry answers with the alias so stored
                    // answers stay `dark` as before; other entries answer
                    // with their canonical registry name.
                    let value_text = if index == 0 {
                        bitty_config::theme::DARK_THEME_ALIAS.to_string()
                    } else {
                        preset.name.to_string()
                    };
                    InitOptionItem {
                        label,
                        value_text,
                        style_fg: Some(preset.foreground),
                        style_bg: Some(preset.background),
                    }
                })
                .collect();
            let picked = {
                // Live theme preview (issue #2435): the step's driver previews
                // the entry under the cursor on every frame through the same
                // palette pipeline `theme.set`/`ThemeChanged` use, and paints
                // the themed strip. No driver (piped/`--yes`) keeps the step
                // exactly as before.
                let mut driver = preview
                    .as_deref_mut()
                    .map(|active| InitThemePreview::new(active, live.as_deref_mut()));
                let has_driver = driver.is_some();
                let mut hook = |item: &InitOptionItem| -> Option<String> {
                    driver.as_mut().and_then(|driver| driver.frame(item, color))
                };
                let hook: Option<InitPickerPreviewLine<'_>> =
                    if has_driver { Some(&mut hook) } else { None };
                init_ask_option_with_input(
                    input,
                    output,
                    "Theme [dark]:",
                    &theme_options,
                    0,
                    color,
                    false,
                    init_parse_theme_answer,
                    &mut history,
                    tty_interactive,
                    hook,
                )
            };
            picked.inspect(|theme| {
                if let Some(active) = preview.as_mut() {
                    active.apply_theme(theme);
                }
            })?
        }
    };
    // Per-step preview: headless reload-path push (fail-soft, no visible
    // effect on its own) plus the user-visible stdout echo in the running
    // preview theme.
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    let font_family = match &overrides.font_family {
        Some(family) => family.clone(),
        None => {
            // Documented monospace stack only (no invented catalog): the
            // shipped default plus its documented fallbacks; any other name
            // is still accepted as typed custom text.
            let families = [
                bitty_config::types::DEFAULT_FONT_FAMILY,
                "JetBrains Mono",
                "monospace",
                "DejaVu Sans Mono",
            ];
            let family_options: Vec<InitOptionItem> = families
                .iter()
                .enumerate()
                .map(|(index, family)| InitOptionItem {
                    label: if index == 0 {
                        format!("{family} (default)")
                    } else {
                        (*family).to_string()
                    },
                    value_text: (*family).to_string(),
                    style_fg: None,
                    style_bg: None,
                })
                .collect();
            init_ask_option_with_input(
                input,
                output,
                &format!(
                    "Font family [{}]:",
                    bitty_config::types::DEFAULT_FONT_FAMILY
                ),
                &family_options,
                0,
                color,
                false,
                init_parse_font_family_answer,
                &mut history,
                tty_interactive,
                None,
            )
            .inspect(|family| {
                if let Some(active) = preview.as_mut() {
                    active.apply_font_family(family);
                }
            })?
        }
    };
    // Per-step preview: headless reload-path push (fail-soft, no visible
    // effect on its own) plus the user-visible stdout echo in the running
    // preview theme.
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    let font_size = match overrides.font_size {
        Some(size) => size,
        None => {
            let sizes = [
                bitty_config::types::DEFAULT_FONT_SIZE,
                11.0,
                13.0,
                14.0,
                16.0,
            ];
            let size_options: Vec<InitOptionItem> = sizes
                .iter()
                .enumerate()
                .map(|(index, size)| {
                    let text = if size.fract() == 0.0 {
                        format!("{}", *size as u32)
                    } else {
                        format!("{size}")
                    };
                    InitOptionItem {
                        label: if index == 0 {
                            format!("{text} (default)")
                        } else {
                            text.clone()
                        },
                        value_text: text,
                        style_fg: None,
                        style_bg: None,
                    }
                })
                .collect();
            init_ask_option_with_input(
                input,
                output,
                &format!(
                    "Font size in points [{}]:",
                    bitty_config::types::DEFAULT_FONT_SIZE
                ),
                &size_options,
                0,
                color,
                false,
                init_parse_font_size_answer,
                &mut history,
                tty_interactive,
                None,
            )
            .inspect(|size| {
                if let Some(active) = preview.as_mut() {
                    active.apply_font_size(*size);
                }
            })?
        }
    };
    // Per-step preview: headless reload-path push (fail-soft, no visible
    // effect on its own) plus the user-visible stdout echo in the running
    // preview theme.
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    if !inplace_steps {
        let _ = writeln!(
            output,
            "\nDecoration (logical pixels; 0 disables; see RFC-0001):"
        );
    }
    let gaps_in = match overrides.gaps_in {
        Some(value) => value,
        None => {
            let values = [
                bitty_config::types::DEFAULT_DECORATION_GAPS_IN_PX,
                0,
                2,
                4,
                8,
                12,
            ];
            let items: Vec<InitOptionItem> = values
                .iter()
                .enumerate()
                .map(|(index, value)| InitOptionItem {
                    label: if index == 0 {
                        format!("{value} (default)")
                    } else if *value == 0 {
                        "0 (disabled)".to_string()
                    } else {
                        format!("{value}")
                    },
                    value_text: format!("{value}"),
                    style_fg: None,
                    style_bg: None,
                })
                .collect();
            init_ask_option_with_input(
                input,
                output,
                &format!(
                    "gaps_in (space between panes) [{}]:",
                    bitty_config::types::DEFAULT_DECORATION_GAPS_IN_PX
                ),
                &items,
                0,
                color,
                false,
                |line| {
                    init_parse_decoration_answer(
                        line,
                        "gaps_in",
                        bitty_config::types::MAX_DECORATION_GAP_PX,
                        bitty_config::types::DEFAULT_DECORATION_GAPS_IN_PX,
                    )
                },
                &mut history,
                tty_interactive,
                None,
            )
            .inspect(|value| {
                if let Some(active) = preview.as_mut() {
                    active.apply_gaps_in(*value);
                }
            })?
        }
    };
    // Per-step preview: headless reload-path push (fail-soft, no visible
    // effect on its own) plus the user-visible stdout echo in the running
    // preview theme.
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    let gaps_out = match overrides.gaps_out {
        Some(value) => value,
        None => {
            let values = [
                bitty_config::types::DEFAULT_DECORATION_GAPS_OUT_PX,
                0,
                2,
                4,
                8,
                12,
            ];
            let items: Vec<InitOptionItem> = values
                .iter()
                .enumerate()
                .map(|(index, value)| InitOptionItem {
                    label: if index == 0 {
                        format!("{value} (default)")
                    } else if *value == 0 {
                        "0 (disabled)".to_string()
                    } else {
                        format!("{value}")
                    },
                    value_text: format!("{value}"),
                    style_fg: None,
                    style_bg: None,
                })
                .collect();
            init_ask_option_with_input(
                input,
                output,
                &format!(
                    "gaps_out (space around the window edge) [{}]:",
                    bitty_config::types::DEFAULT_DECORATION_GAPS_OUT_PX
                ),
                &items,
                0,
                color,
                false,
                |line| {
                    init_parse_decoration_answer(
                        line,
                        "gaps_out",
                        bitty_config::types::MAX_DECORATION_GAP_PX,
                        bitty_config::types::DEFAULT_DECORATION_GAPS_OUT_PX,
                    )
                },
                &mut history,
                tty_interactive,
                None,
            )
            .inspect(|value| {
                if let Some(active) = preview.as_mut() {
                    active.apply_gaps_out(*value);
                }
            })?
        }
    };
    // Per-step preview: headless reload-path push (fail-soft, no visible
    // effect on its own) plus the user-visible stdout echo in the running
    // preview theme.
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    let border = match overrides.border {
        Some(value) => value,
        None => {
            let values = [
                bitty_config::types::DEFAULT_DECORATION_BORDER_PX,
                0,
                2,
                4,
                8,
            ];
            let items: Vec<InitOptionItem> = values
                .iter()
                .enumerate()
                .map(|(index, value)| InitOptionItem {
                    label: if index == 0 {
                        format!("{value} (default)")
                    } else if *value == 0 {
                        "0 (disabled)".to_string()
                    } else {
                        format!("{value}")
                    },
                    value_text: format!("{value}"),
                    style_fg: None,
                    style_bg: None,
                })
                .collect();
            init_ask_option_with_input(
                input,
                output,
                &format!(
                    "border (frame thickness) [{}]:",
                    bitty_config::types::DEFAULT_DECORATION_BORDER_PX
                ),
                &items,
                0,
                color,
                false,
                |line| {
                    init_parse_decoration_answer(
                        line,
                        "border",
                        bitty_config::types::MAX_DECORATION_BORDER_PX,
                        bitty_config::types::DEFAULT_DECORATION_BORDER_PX,
                    )
                },
                &mut history,
                tty_interactive,
                None,
            )
            .inspect(|value| {
                if let Some(active) = preview.as_mut() {
                    active.apply_border(*value);
                }
            })?
        }
    };
    // Per-step preview: headless reload-path push (fail-soft, no visible
    // effect on its own) plus the user-visible stdout echo in the running
    // preview theme.
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    let radius = match overrides.radius {
        Some(value) => value,
        None => {
            let values = [
                bitty_config::types::DEFAULT_DECORATION_RADIUS_PX,
                0,
                4,
                8,
                12,
                16,
            ];
            let items: Vec<InitOptionItem> = values
                .iter()
                .enumerate()
                .map(|(index, value)| InitOptionItem {
                    label: if index == 0 {
                        format!("{value} (default)")
                    } else if *value == 0 {
                        "0 (disabled)".to_string()
                    } else {
                        format!("{value}")
                    },
                    value_text: format!("{value}"),
                    style_fg: None,
                    style_bg: None,
                })
                .collect();
            init_ask_option_with_input(
                input,
                output,
                &format!(
                    "radius (corner rounding) [{}]:",
                    bitty_config::types::DEFAULT_DECORATION_RADIUS_PX
                ),
                &items,
                0,
                color,
                false,
                |line| {
                    init_parse_decoration_answer(
                        line,
                        "radius",
                        bitty_config::types::MAX_DECORATION_RADIUS_PX,
                        bitty_config::types::DEFAULT_DECORATION_RADIUS_PX,
                    )
                },
                &mut history,
                tty_interactive,
                None,
            )
            .inspect(|value| {
                if let Some(active) = preview.as_mut() {
                    active.apply_radius(*value);
                }
            })?
        }
    };
    // Per-step preview: headless reload-path push (fail-soft, no visible
    // effect on its own) plus the user-visible stdout echo in the running
    // preview theme.
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    if !inplace_steps {
        let _ = writeln!(output, "\nBehavior:");
    }
    let scrollback = match overrides.scrollback {
        Some(value) => value,
        None => {
            let default_scroll = bitty_config::types::TerminalConfig::default().scrollback;
            let mut values = vec![default_scroll, 0, 5_000, 20_000, 50_000, 100_000];
            values.dedup();
            let items: Vec<InitOptionItem> = values
                .iter()
                .enumerate()
                .map(|(index, value)| InitOptionItem {
                    label: if index == 0 {
                        format!("{value} (default)")
                    } else if *value == 0 {
                        "0 (disabled)".to_string()
                    } else {
                        format!("{value}")
                    },
                    value_text: format!("{value}"),
                    style_fg: None,
                    style_bg: None,
                })
                .collect();
            init_ask_option_with_input(
                input,
                output,
                &format!("Scrollback lines [{default_scroll}]:"),
                &items,
                0,
                color,
                false,
                init_parse_scrollback_answer,
                &mut history,
                tty_interactive,
                None,
            )
            .inspect(|value| {
                if let Some(active) = preview.as_mut() {
                    active.apply_scrollback(*value);
                }
            })?
        }
    };
    // Per-step preview: the scrollback value is restart-required and stays
    // staged for confirm; the headless push is a fail-soft no-op without a
    // live session while the stdout echo still shows the running appearance
    // preview (the user-visible half).
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    let close_confirm = match overrides.close_confirm {
        Some(mode) => mode,
        None => {
            // Value texts use the parser spellings (`1` for the default;
            // `when_busy` is display-only and is rejected by the parser).
            let items = vec![
                InitOptionItem {
                    label: "when_busy — confirm only while a foreground job runs (default)"
                        .to_string(),
                    value_text: "1".to_string(),
                    style_fg: None,
                    style_bg: None,
                },
                InitOptionItem {
                    label: "always — confirm every view/window close".to_string(),
                    value_text: "always".to_string(),
                    style_fg: None,
                    style_bg: None,
                },
                InitOptionItem {
                    label: "never — never confirm".to_string(),
                    value_text: "never".to_string(),
                    style_fg: None,
                    style_bg: None,
                },
            ];
            init_ask_option_with_input(
                input,
                output,
                "Close confirm [1 when_busy]:",
                &items,
                0,
                color,
                true,
                init_parse_close_confirm_answer,
                &mut history,
                tty_interactive,
                None,
            )
            .inspect(|mode| {
                if let Some(active) = preview.as_mut() {
                    active.apply_close_confirm(*mode);
                }
            })?
        }
    };
    // Per-step preview: close-confirm takes effect on confirm; the headless
    // push is a fail-soft no-op without a live session while the stdout echo
    // still shows the running appearance preview (the user-visible half).
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    let preset_options = vec![
        InitOptionItem {
            label: "default — shipped Alt-as-Mod map (Alt+h/j/k/l, Alt+1..9, Alt+u/i)".to_string(),
            value_text: "default".to_string(),
            style_fg: None,
            style_bg: None,
        },
        InitOptionItem {
            label: "vim — write that map explicitly (tweakable starting point)".to_string(),
            value_text: "vim".to_string(),
            style_fg: None,
            style_bg: None,
        },
    ];
    let key_preset = init_ask_option_with_input(
        input,
        output,
        "Keybindings [1 default / 2 vim]:",
        &preset_options,
        0,
        color,
        true,
        init_parse_preset_answer,
        &mut history,
        tty_interactive,
        None,
    )?;
    if let Some(active) = preview.as_mut() {
        active.apply_key_preset(key_preset);
    }
    // Final per-step preview: the key preset rides the app half of the reload
    // path (stashed for a future headed owner via adopt_live_config); the
    // stdout echo shows the running appearance preview. Fail-soft without a
    // live session.
    if let (Some(active), Some(runtime)) = (preview.as_deref(), live.as_mut()) {
        let _ = init_preview_push_live(runtime, active);
    }
    if let Some(active) = preview.as_deref() {
        init_emit_step_preview_echo(output, active, color, inplace_steps, &mut preview_rows);
    }
    Ok(InitAnswers {
        shell,
        theme,
        font_family,
        font_size,
        gaps_in,
        gaps_out,
        border,
        radius,
        scrollback,
        close_confirm,
        key_preset,
    })
}

/// Outcome of [`write_init_config`].
#[derive(Debug)]
pub(crate) struct InitWriteOutcome {
    /// File that was written.
    pub(crate) path: std::path::PathBuf,
    /// Backup of the replaced file, if any: a collision-free `<name>.bak`
    /// (or `<name>.bak.N` when that name is taken) sibling. An older backup
    /// is never overwritten.
    pub(crate) backup: Option<std::path::PathBuf>,
    /// True when an existing file was replaced via `--force`.
    pub(crate) updated: bool,
}

/// Why [`write_init_config`] refused or failed.
#[derive(Debug)]
pub(crate) enum InitWriteError {
    /// Usage-level refusal (exists without `--force`, generated content
    /// invalid): the caller exits 2.
    Refused(String),
    /// Filesystem failure (mkdir/read/backup/write): the caller exits 1.
    Io(String),
}

/// Writes wizard output to `target` (idempotent contract):
///
/// - The rendered content is validated via `parse_lua_config` BEFORE any
///   filesystem mutation, so the wizard never writes a file startup would
///   reject.
/// - An existing file is never overwritten without `force` ([`InitWriteError::Refused`]).
/// - With `force`, the previous bytes are copied to a collision-free
///   `<file>.bak[.N]` sibling (exclusive creation, synced) before the
///   replacement, so the sole recovery copy is never overwritten.
/// - Replacements write and sync a unique sibling temporary file, then rename
///   over the target (the rename is the commit point); new files use exclusive
///   creation. A failed write leaves the previous bytes in place.
/// - New and replaced files, and their `.bak` recovery copies, are created
///   owner-only (`0600` on Unix): configuration can name local resources and
///   must never be group/world readable.
/// - Parent directories are created as needed.
///
/// Total: every failure maps to [`InitWriteError`], never a panic.
pub(crate) fn write_init_config(
    target: &std::path::Path,
    content: &str,
    force: bool,
) -> Result<InitWriteOutcome, InitWriteError> {
    {
        let source = bitty_config::plan::ConfigSource::new(
            bitty_config::plan::LayerKind::User,
            Some(target.display().to_string()),
        );
        bitty_config::file::parse_lua_config(content, &source).map_err(|err| {
            InitWriteError::Refused(format!(
                "bitty init: generated config is invalid ({err}) — refusing to write"
            ))
        })?;
    }
    let existing = match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(InitWriteError::Refused(format!(
                    "bitty init: refusing to write through symlink '{}'",
                    target.display()
                )));
            }
            if !meta.is_file() {
                return Err(InitWriteError::Refused(format!(
                    "bitty init: '{}' is not a regular file; refusing to replace it",
                    target.display()
                )));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(InitWriteError::Io(format!(
                "bitty init: cannot inspect '{}': {err}",
                target.display()
            )));
        }
    };
    if existing && !force {
        return Err(InitWriteError::Refused(format!(
            "bitty init: '{}' already exists (re-run with --force to overwrite; a .bak backup is kept)",
            target.display()
        )));
    }
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| {
                InitWriteError::Io(format!(
                    "bitty init: cannot create '{}': {err}",
                    parent.display()
                ))
            })?;
        }
    }
    let backup = if existing {
        Some(write_recoverable_backup(target)?)
    } else {
        None
    };
    if existing {
        replace_atomically(target, content)?;
    } else {
        create_new_exclusively(target, content)?;
    }
    Ok(InitWriteOutcome {
        path: target.to_path_buf(),
        backup,
        updated: existing,
    })
}

/// Resolves the centralized `.backups/` directory for `target`.
///
/// Profiles under `<config_root>/profiles/` map to `<config_root>/.backups/profiles/`
/// so all backups live inside one `<config_root>/.backups/` hierarchy rather than
/// cluttering `profiles/` or `<config_root>/`.
pub(crate) fn config_backup_dir_for(target: &std::path::Path) -> std::path::PathBuf {
    let parent = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => std::path::Path::new("."),
    };
    if parent.file_name().is_some_and(|name| name == "profiles") {
        if let Some(config_root) = parent.parent() {
            let root = if config_root.as_os_str().is_empty() {
                std::path::Path::new(".")
            } else {
                config_root
            };
            return root.join(CONFIG_BACKUP_DIR_NAME).join("profiles");
        }
    }
    parent.join(CONFIG_BACKUP_DIR_NAME)
}

/// Returns the canonical `<backup_dir>/<file_name>.bak` path for `target`.
pub(crate) fn config_backup_path_for(target: &std::path::Path) -> std::path::PathBuf {
    let name = target.file_name().map_or_else(
        || "config.lua".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    config_backup_dir_for(target).join(format!("{name}.bak"))
}

fn ensure_single_backup_dir(dir: &std::path::Path) -> Result<(), std::io::Error> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "backup directory '{}' is not a regular directory",
                        dir.display()
                    ),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            match builder.create(dir) {
                Ok(()) => Ok(()),
                Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let meta = std::fs::symlink_metadata(dir)?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            format!(
                                "backup directory '{}' is not a regular directory",
                                dir.display()
                            ),
                        ));
                    }
                    Ok(())
                }
                Err(create_err) => Err(create_err),
            }
        }
        Err(err) => Err(err),
    }
}

/// Ensures `backup_dir` (and `.backups` parent for `.backups/profiles`) exists
/// as a non-symlink owner-only (`0700` on Unix) directory.
pub(crate) fn ensure_config_backup_dir(backup_dir: &std::path::Path) -> Result<(), std::io::Error> {
    if backup_dir
        .file_name()
        .is_some_and(|name| name == "profiles")
    {
        if let Some(root_backups) = backup_dir.parent() {
            if !root_backups.as_os_str().is_empty() {
                ensure_single_backup_dir(root_backups)?;
            }
        }
    }
    ensure_single_backup_dir(backup_dir)
}

/// Writes `content` to `target`, preserving any previous selector bytes in a
/// single rolling `<config_root>/.backups/<selector>.bak` copy instead of
/// accumulating `.bak.N` siblings across repeated profile switches.
pub(crate) fn write_selector_with_rolling_backup(
    target: &std::path::Path,
    content: &str,
) -> Result<InitWriteOutcome, InitWriteError> {
    {
        let source = bitty_config::plan::ConfigSource::new(
            bitty_config::plan::LayerKind::User,
            Some(target.display().to_string()),
        );
        bitty_config::file::parse_lua_config(content, &source).map_err(|err| {
            InitWriteError::Refused(format!(
                "bitty init: generated config is invalid ({err}) — refusing to write"
            ))
        })?;
    }
    let existing = match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(InitWriteError::Refused(format!(
                    "bitty init: refusing to write through symlink '{}'",
                    target.display()
                )));
            }
            if !meta.is_file() {
                return Err(InitWriteError::Refused(format!(
                    "bitty init: '{}' is not a regular file; refusing to replace it",
                    target.display()
                )));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(InitWriteError::Io(format!(
                "bitty init: cannot inspect '{}': {err}",
                target.display()
            )));
        }
    };
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| {
                InitWriteError::Io(format!(
                    "bitty init: cannot create '{}': {err}",
                    parent.display()
                ))
            })?;
        }
    }
    let backup = if existing {
        let meta = std::fs::metadata(target).map_err(|err| {
            InitWriteError::Io(format!(
                "bitty init: cannot inspect '{}': {err}",
                target.display()
            ))
        })?;
        if meta.len() > bitty_config::file::MAX_CONFIG_FILE_BYTES as u64 {
            return Err(InitWriteError::Refused(format!(
                "bitty init: '{}' exceeds {} bytes; refusing to back up and replace it",
                target.display(),
                bitty_config::file::MAX_CONFIG_FILE_BYTES
            )));
        }
        let previous = std::fs::read_to_string(target).map_err(|err| {
            InitWriteError::Io(format!(
                "bitty init: cannot read '{}': {err}",
                target.display()
            ))
        })?;
        let backup_dir = config_backup_dir_for(target);
        ensure_config_backup_dir(&backup_dir).map_err(|err| {
            InitWriteError::Io(format!(
                "bitty init: cannot prepare backup directory '{}': {err}",
                backup_dir.display()
            ))
        })?;
        let backup_path = config_backup_path_for(target);
        if let Ok(meta) = std::fs::symlink_metadata(&backup_path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(InitWriteError::Refused(format!(
                    "bitty init: refusing to overwrite non-regular backup '{}'",
                    backup_path.display()
                )));
            }
        }
        replace_atomically(&backup_path, &previous)?;
        Some(backup_path)
    } else {
        None
    };
    if existing {
        replace_atomically(target, content)?;
    } else {
        create_new_exclusively(target, content)?;
    }
    Ok(InitWriteOutcome {
        path: target.to_path_buf(),
        backup,
        updated: existing,
    })
}

/// Copies the current bytes to a collision-free `<backup_dir>/<name>.bak[.N]`
/// path inside `<config_root>/.backups/` using `create_new` so an older
/// recovery copy is never overwritten.
fn write_recoverable_backup(
    target: &std::path::Path,
) -> Result<std::path::PathBuf, InitWriteError> {
    let meta = std::fs::metadata(target).map_err(|err| {
        InitWriteError::Io(format!(
            "bitty init: cannot inspect '{}': {err}",
            target.display()
        ))
    })?;
    if meta.len() > bitty_config::file::MAX_CONFIG_FILE_BYTES as u64 {
        return Err(InitWriteError::Refused(format!(
            "bitty init: '{}' exceeds {} bytes; refusing to back up and replace it",
            target.display(),
            bitty_config::file::MAX_CONFIG_FILE_BYTES
        )));
    }
    let previous = std::fs::read(target).map_err(|err| {
        InitWriteError::Io(format!(
            "bitty init: cannot read '{}': {err}",
            target.display()
        ))
    })?;
    let backup_dir = config_backup_dir_for(target);
    ensure_config_backup_dir(&backup_dir).map_err(|err| {
        InitWriteError::Io(format!(
            "bitty init: cannot prepare backup directory '{}': {err}",
            backup_dir.display()
        ))
    })?;
    let name = target.file_name().map_or_else(
        || "config.lua".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    for attempt in 0..=INIT_MAX_BACKUP_ATTEMPTS {
        let candidate = if attempt == 0 {
            backup_dir.join(format!("{name}.bak"))
        } else {
            backup_dir.join(format!("{name}.bak.{attempt}"))
        };
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        restrict_to_owner(&mut options);
        match options.open(&candidate) {
            Ok(mut file) => {
                file.write_all(&previous).map_err(|err| {
                    InitWriteError::Io(format!(
                        "bitty init: cannot write backup '{}': {err}",
                        candidate.display()
                    ))
                })?;
                file.sync_all().map_err(|err| {
                    InitWriteError::Io(format!(
                        "bitty init: cannot sync backup '{}': {err}",
                        candidate.display()
                    ))
                })?;
                sync_parent_dir(&candidate);
                if backup_dir
                    .file_name()
                    .is_some_and(|dir_name| dir_name == "profiles")
                {
                    crate::profile::prune_excess_profile_backups(&backup_dir, &name, &candidate);
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(InitWriteError::Io(format!(
                    "bitty init: cannot create backup '{}': {err}",
                    candidate.display()
                )));
            }
        }
    }
    Err(InitWriteError::Io(format!(
        "bitty init: exhausted {INIT_MAX_BACKUP_ATTEMPTS} backup names in '{}'; remove an old .bak file",
        backup_dir.display()
    )))
}

/// Creates a brand-new file with `create_new` (never overwrites), writes and
/// syncs it. A partial file from a failed write is removed. The file is
/// owner-only from creation: configuration can name local resources and must
/// never be group/world readable.
fn create_new_exclusively(target: &std::path::Path, content: &str) -> Result<(), InitWriteError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    restrict_to_owner(&mut options);
    let mut file = options.open(target).map_err(|err| {
        InitWriteError::Io(format!(
            "bitty init: cannot create '{}': {err}",
            target.display()
        ))
    })?;
    let result = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all());
    if let Err(err) = result {
        drop(file);
        let _ = std::fs::remove_file(target);
        return Err(InitWriteError::Io(format!(
            "bitty init: cannot write '{}': {err}",
            target.display()
        )));
    }
    // A brand-new file's directory entry needs the same durability as an
    // atomic replace: a crash right after the first activation must not lose
    // the selector while its bytes are already synced.
    sync_parent_dir(target);
    Ok(())
}

/// Replaces an existing file atomically: write a unique sibling temp,
/// sync it, then rename over the target (the rename is the commit point).
/// The replacement is owner-only from creation, independent of the mode the
/// previous file happened to carry.
fn replace_atomically(target: &std::path::Path, content: &str) -> Result<(), InitWriteError> {
    let parent = target.parent().unwrap_or_else(|| std::path::Path::new("."));
    let name = target.file_name().map_or_else(
        || "config.lua".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let mut temp = None;
    for _ in 0..INIT_MAX_TEMP_ATTEMPTS {
        let counter = INIT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.tmp-{}-{counter}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        restrict_to_owner(&mut options);
        match options.open(&candidate) {
            Ok(file) => {
                temp = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(InitWriteError::Io(format!(
                    "bitty init: cannot create temporary file beside '{}': {err}",
                    target.display()
                )));
            }
        }
    }
    let Some((temp_path, mut file)) = temp else {
        return Err(InitWriteError::Io(format!(
            "bitty init: exhausted temporary file names beside '{}'",
            target.display()
        )));
    };
    let write_result = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(InitWriteError::Io(format!(
            "bitty init: cannot write temporary file for '{}': {err}",
            target.display()
        )));
    }
    if let Err(err) = std::fs::rename(&temp_path, target) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(InitWriteError::Io(format!(
            "bitty init: cannot replace '{}': {err}",
            target.display()
        )));
    }
    // The file bytes are synced above; the directory entry that now names
    // them must be synced too, or a crash can lose the replace while the
    // selector still reads as the previous bytes.
    sync_parent_dir(target);
    Ok(())
}

/// Apply owner-only creation mode on Unix.
///
/// Configuration can name local resources (shells, fonts, image roots), so a
/// freshly created selector, profile, or recovery copy must never be
/// group/world readable, not even between create and a later chmod. Other
/// platforms keep their default ACL handling.
fn restrict_to_owner(options: &mut std::fs::OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = options;
}

/// Flushes the directory entry for `path` after an atomic replace.
///
/// Best-effort: platforms that cannot fsync a directory (Windows) keep the
/// historical behavior, and a directory that cannot be opened adds no second
/// failure to an already successful write.
fn sync_parent_dir(path: &std::path::Path) {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }
}

/// Explicit legacy migration (`bitty init --migrate`, CTX-1404).
///
/// Copies the complete legacy `init.lua` bytes into `profiles/default.lua`
/// without reserializing them, validates the profile, proves the effective
/// values are unchanged, then replaces the legacy file with the thin
/// selector. The original bytes are preserved in the selector write's
/// collision-free backup. Nothing is written on any validation failure.
///
/// The legacy file is inspected with `symlink_metadata` (never followed) and
/// its size is bounded before any read. An existing destination profile is
/// reused only when it already holds the legacy bytes; different content
/// requires `--force`, which keeps the replaced bytes in the ordinary
/// collision-free backup. A previous `init --profile default` on a legacy
/// layout therefore never dead-ends the migration (#2349).
fn run_init_migrate(target: &std::path::Path, force: bool) -> i32 {
    let legacy_meta = match std::fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "bitty init: --migrate needs an existing legacy config at '{}'",
                target.display()
            );
            return 2;
        }
        Err(err) => {
            eprintln!(
                "bitty init: cannot inspect legacy config '{}': {err}",
                target.display()
            );
            return 1;
        }
    };
    if legacy_meta.file_type().is_symlink() {
        eprintln!(
            "bitty init: refusing to migrate through symlink '{}'",
            target.display()
        );
        return 2;
    }
    if !legacy_meta.is_file() {
        eprintln!(
            "bitty init: '{}' is not a regular file; refusing to migrate it",
            target.display()
        );
        return 2;
    }
    if legacy_meta.len() > bitty_config::file::MAX_CONFIG_FILE_BYTES as u64 {
        eprintln!(
            "bitty init: '{}' exceeds {} bytes; refusing to read or migrate it",
            target.display(),
            bitty_config::file::MAX_CONFIG_FILE_BYTES
        );
        return 2;
    }
    let original = match std::fs::read_to_string(target) {
        Ok(content) => content,
        Err(err) => {
            eprintln!(
                "bitty init: cannot read legacy config '{}': {err}",
                target.display()
            );
            return 1;
        }
    };
    let legacy_layer = match bitty_config::file::load_user_layer(target) {
        Ok(layer) => layer,
        Err(err) => {
            eprintln!("bitty init: cannot migrate '{}': {err}", target.display());
            return 2;
        }
    };
    if legacy_layer.plan.selector.is_some() {
        eprintln!(
            "bitty init: '{}' is already a profile selector; nothing to migrate",
            target.display()
        );
        return 2;
    }
    let profile_dir = target
        .parent()
        .map(|parent| parent.join(bitty_config::file::PROFILES_DIR_NAME))
        .unwrap_or_else(|| std::path::PathBuf::from(bitty_config::file::PROFILES_DIR_NAME));
    let profile_path = profile_dir.join(format!("{DEFAULT_PROFILE_NAME}.lua"));
    let destination_present = match std::fs::symlink_metadata(&profile_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                eprintln!(
                    "bitty init: migration destination '{}' is a symlink; refusing to reuse or replace it",
                    profile_path.display()
                );
                return 2;
            }
            if !meta.is_file() {
                eprintln!(
                    "bitty init: migration destination '{}' is not a regular file; refusing to reuse or replace it",
                    profile_path.display()
                );
                return 2;
            }
            if meta.len() > bitty_config::file::MAX_CONFIG_FILE_BYTES as u64 {
                eprintln!(
                    "bitty init: migration destination '{}' exceeds {} bytes; refusing to overwrite it",
                    profile_path.display(),
                    bitty_config::file::MAX_CONFIG_FILE_BYTES
                );
                return 2;
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            eprintln!(
                "bitty init: cannot inspect migration destination '{}': {err}",
                profile_path.display()
            );
            return 1;
        }
    };
    let destination_matches = if destination_present {
        match std::fs::read(&profile_path) {
            Ok(bytes) => bytes == original.as_bytes(),
            Err(err) => {
                eprintln!(
                    "bitty init: cannot read migration destination '{}': {err}",
                    profile_path.display()
                );
                return 1;
            }
        }
    } else {
        false
    };
    if destination_present && !destination_matches && !force {
        eprintln!(
            "bitty init: migration destination '{}' already exists with different content; re-run `bitty init --migrate --force` to replace it (a collision-free .bak backup is kept), or remove/rename it first",
            profile_path.display()
        );
        return 2;
    }
    let empty_cli = bitty_config::file::CliOverrides::default();
    let legacy_effective = match bitty_config::file::resolve_effective_with_profiles(
        Some(legacy_layer),
        Vec::new(),
        &empty_cli,
    ) {
        Ok(merged) => merged.effective,
        Err(err) => {
            eprintln!("bitty init: cannot resolve legacy config: {err}");
            return 2;
        }
    };
    let profile_source = bitty_config::plan::ConfigSource::new(
        bitty_config::plan::LayerKind::Profile,
        Some(profile_path.display().to_string()),
    );
    let profile_plan = match bitty_config::file::parse_lua_config(&original, &profile_source) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("bitty init: legacy config is not valid as a profile: {err}");
            return 2;
        }
    };
    let profile_plan = match bitty_config::migration::migrate(profile_plan) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("bitty init: legacy config cannot be migrated: {err}");
            return 2;
        }
    };
    let profile_layer = bitty_config::LayeredPlan::new(profile_source, profile_plan);
    let selector_content = render_selector_lua(DEFAULT_PROFILE_NAME);
    let selector_source = bitty_config::plan::ConfigSource::new(
        bitty_config::plan::LayerKind::User,
        Some(target.display().to_string()),
    );
    let selector_plan =
        match bitty_config::file::parse_lua_config(&selector_content, &selector_source) {
            Ok(plan) => plan,
            Err(err) => {
                eprintln!("bitty init: generated selector is invalid: {err}");
                return 1;
            }
        };
    let selector_layer = bitty_config::LayeredPlan::new(selector_source, selector_plan);
    let migrated_effective = match bitty_config::file::resolve_effective_with_profiles(
        Some(selector_layer),
        vec![profile_layer],
        &empty_cli,
    ) {
        Ok(merged) => merged.effective,
        Err(err) => {
            eprintln!("bitty init: migrated configuration does not validate: {err}");
            return 2;
        }
    };
    if migrated_effective != legacy_effective {
        eprintln!(
            "bitty init: migration would change effective values; refusing to rewrite '{}'. Keep the legacy file or migrate manually.",
            target.display()
        );
        return 2;
    }
    println!(
        "bitty init: migrating legacy '{}' to profile '{}'",
        target.display(),
        profile_path.display()
    );
    let profile_outcome = if destination_matches {
        println!(
            "bitty init: '{}' already matches the legacy configuration; reusing it",
            profile_path.display()
        );
        None
    } else {
        match write_init_config(&profile_path, &original, force) {
            Ok(outcome) => Some(outcome),
            Err(InitWriteError::Refused(message)) => {
                eprintln!("{message}");
                return 2;
            }
            Err(InitWriteError::Io(message)) => {
                eprintln!("{message}");
                return 1;
            }
        }
    };
    match write_init_config(target, &selector_content, true) {
        Ok(selector_outcome) => {
            if let Some(backup) = &selector_outcome.backup {
                println!(
                    "bitty init: preserved legacy bytes in '{}'",
                    backup.display()
                );
            }
            if let Some(outcome) = &profile_outcome {
                if let Some(backup) = &outcome.backup {
                    println!(
                        "bitty init: preserved previous profile bytes in '{}'",
                        backup.display()
                    );
                }
            }
            println!(
                "bitty init: migrated to '{}' + selector '{}'",
                profile_path.display(),
                selector_outcome.path.display()
            );
            println!("bitty init: validate any time with `bitty config check`");
            0
        }
        Err(InitWriteError::Refused(message)) => {
            eprintln!("{message}");
            eprintln!(
                "bitty init: migrated profile '{}' is not active; fix the selector, then run `bitty config profile use {DEFAULT_PROFILE_NAME}`",
                profile_path.display()
            );
            2
        }
        Err(InitWriteError::Io(message)) => {
            eprintln!("{message}");
            eprintln!(
                "bitty init: migrated profile '{}' is not active; fix the selector, then run `bitty config profile use {DEFAULT_PROFILE_NAME}`",
                profile_path.display()
            );
            1
        }
    }
}

/// Short usage for `bitty init` (stdout on `--help`-style flows, stderr on
/// fail-closed exit 2).
pub(crate) fn init_usage() -> String {
    "usage: bitty init [--yes] [--force] [--profile NAME] [--migrate] [VALUE FLAGS] [--config PATH]\n\
     \n\
     Opt-in setup wizard (never auto-runs): shell /\n\
     theme / font family+size / decoration (gaps_in, gaps_out, border,\n\
     radius) / scrollback / close_confirm / keybinding-preset picks, then\n\
     writes profile defaults with shipped keys only (no secrets, no network).\n\
     Bare init writes profiles/default.lua plus a thin init.lua selector;\n\
     --profile NAME writes only profiles/NAME.lua and never activates it.\n\
     First-class presets minimal|dark|light seed deterministic profiles\n\
     without prompting; other names keep the generated defaults. Presets\n\
     never read $SHELL or BITTY_PROFILE.\n\
     \n\
     flags:\n\
     \x20 --yes     skip prompts; write sane defaults ($SHELL when clean, dark\n\
     \x20           theme, shipped font/decoration/scrollback/close_confirm,\n\
     \x20           shipped keymap defaults)\n\
     \x20 --force   overwrite existing generated files (collision-free .bak backups)\n\
     \x20 --profile NAME  create/refresh only profiles/NAME.lua; no selector\n\
     \x20           change, no plugin/extension/shell follow-up\n\
     \x20 --profile minimal  smallest seed: one theme key, shipped defaults elsewhere\n\
     \x20 --profile dark     generated defaults with the dark theme family\n\
     \x20 --profile light    generated defaults with the github-light palette\n\
     \x20 --migrate move an existing legacy init.lua to profiles/default.lua\n\
     \x20           and replace init.lua with the thin selector (never implied\n\
     \x20           by --force alone). Value flags are refused because the\n\
     \x20           legacy bytes are copied as-is; --force also replaces an\n\
     \x20           existing profiles/default.lua (collision-free .bak backup)\n\
     \n\
     value flags (answer one step, skip its prompt; validated fail-closed):\n\
     \x20 --theme NAME         preset name or alias (e.g. dark, tokyo-night)\n\
     \x20 --font-family NAME   font family (<= 128 bytes)\n\
     \x20 --font-size PTS      point size within (0, 128]\n\
     \x20 --scrollback LINES   scrollback lines within [0, 100000]\n\
     \x20 --close-confirm MODE always | when_busy | never\n\
     \x20 --gaps-in PX         pane gap within [0, 32] (decoration.gaps_in)\n\
     \x20 --gaps-out PX        edge gap within [0, 32] (decoration.gaps_out)\n\
     \x20 --border PX          frame thickness within [0, 8]\n\
     \x20 --radius PX          corner radius within [0, 16]\n\
     \x20 --plugins IDS        comma-separated bundled ids (e.g. bitty-terminal.shell-integration)\n\
     \x20 --no-plugins         select no plugins (wins over --plugins)\n\
     \n\
     follow-ups (#1913, offline-safe, no network/secrets without opt-in):\n\
     \x20 --with-components / --no-with-components  print extension install hints\n\
     \x20 --print-shell-init / --no-print-shell-init  print the shell-init handoff line\n\
     \n\
     target: --config PATH wins, else BITTY_CONFIG, else\n\
     $XDG_CONFIG_HOME/bitty/init.lua (fallback ~/.config/bitty/init.lua);\n\
     profiles live beside it under profiles/<name>.lua.\n\
     Shell integration (Tab completion + OSC 7/133 prompt hooks) is separate:\n\
     after init, run `bitty shell-init --help` and eval the line for your shell.\n\
     Without --force an existing file is never overwritten (exit 2).\n\
     Without a TTY on stdin, prompts are skipped only with --yes or a preset\n\
     profile (exit 2 otherwise, never a hang). Re-runs are idempotent: same\n\
     answers write the same files. Validate any file any time with\n\
     `bitty config check`."
        .to_string()
}

/// Hermetic environment for [`run_init_subcommand_with_io`]: every value the
/// dispatch reads is injected so tests touch neither process env, the real
/// TTY, nor the host filesystem root policy.
pub(crate) struct InitEnv<'a> {
    /// Stands in for `BITTY_CONFIG`.
    pub(crate) bitty_config: Option<&'a str>,
    /// Stands in for `BITTY_PROFILE` (named profile request).
    pub(crate) bitty_profile: Option<&'a str>,
    /// Stands in for `SHELL`.
    pub(crate) shell: Option<&'a str>,
    /// Stands in for `XDG_CONFIG_HOME`.
    pub(crate) xdg_config_home: Option<&'a str>,
    /// Stands in for `XDG_DATA_HOME` (local plugin store root).
    pub(crate) xdg_data_home: Option<&'a str>,
    /// Stands in for `HOME` (XDG fallback root).
    pub(crate) home: Option<&'a str>,
    /// Stands in for `APPDATA` (Windows roaming config / fallback data root).
    pub(crate) appdata: Option<&'a str>,
    /// Stands in for `LOCALAPPDATA` (Windows local data / fallback config root).
    pub(crate) localappdata: Option<&'a str>,
    /// Whether stdin is a TTY; `false` without `--yes` fails closed.
    pub(crate) stdin_is_tty: bool,
    /// Stands in for the host platform default-shell probe (CTX-1755).
    /// `None` uses the real [`init_platform_default_shell`]; tests inject a
    /// resolver here so the dispatch path is exercised hermetically (the
    /// same seam style as the injected `shell_exists` predicate).
    pub(crate) platform_shell:
        Option<&'a dyn Fn() -> Result<Option<String>, crate::spawn::UnresolvedDefaultShell>>,
}

/// Runs `bitty init`; returns the process exit code.
///
/// - `0`: wrote the file (prints the target plus what changed).
/// - `2`: usage-level refusal (unexpected args, invalid value flag, non-TTY
///   without `--yes`, existing file without `--force`) — nothing was written.
/// - `1`: aborted prompts (EOF / too many retries) or filesystem failure.
pub(crate) fn run_init_subcommand(args: &Args) -> i32 {
    let bitty_config_env = std::env::var("BITTY_CONFIG").ok();
    let shell_env = std::env::var("SHELL").ok();
    run_init_subcommand_with_env(args, bitty_config_env.as_deref(), shell_env.as_deref())
}

/// [`run_init_subcommand`] with injected `BITTY_CONFIG`/`SHELL` values; the
/// remaining environment (XDG/Windows roots, `BITTY_PROFILE`, TTY-ness) is
/// read live. Tests use [`run_init_subcommand_with_io`] for full hermeticity.
pub(crate) fn run_init_subcommand_with_env(
    args: &Args,
    bitty_config_env: Option<&str>,
    shell_env: Option<&str>,
) -> i32 {
    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    let data_home = std::env::var("XDG_DATA_HOME").ok();
    let home = std::env::var("HOME").ok();
    let appdata = std::env::var("APPDATA").ok();
    let localappdata = std::env::var("LOCALAPPDATA").ok();
    let profile = std::env::var("BITTY_PROFILE").ok();
    let env = InitEnv {
        bitty_config: bitty_config_env,
        bitty_profile: profile.as_deref(),
        shell: shell_env,
        xdg_config_home: xdg.as_deref(),
        xdg_data_home: data_home.as_deref(),
        home: home.as_deref(),
        appdata: appdata.as_deref(),
        localappdata: localappdata.as_deref(),
        stdin_is_tty: std::io::stdin().is_terminal(),
        platform_shell: None,
    };
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run_init_subcommand_with_io(args, &env, &mut stdin.lock(), &mut stdout.lock())
}

/// Baseline for the TTY live preview (p3 of #1806, CTX-1071; live wiring p4
/// CTX-1119 DEC-0108).
///
/// Best-effort load of the effective config with the same layering as
/// startup (`CLI > file > profile > defaults`):
/// explicit `--config`/`BITTY_CONFIG` plus the XDG default probe for the
/// user file, `--profile`/`BITTY_PROFILE` for the profile chain (via
/// `load_profile_chain_with_env` with the injected XDG roots), and the CLI
/// appearance overrides (`--theme`/`--font-family`/`--font-size`/`--opacity`
/// via `crate::config_cli::cli_overrides_from_args`). `--safe` stays on the
/// built-in safe config (which equals `fallback_builtin`).
///
/// Never blocks the wizard: a missing file, an unreadable/invalid file or
/// profile, or a merge failure all fall back to `fallback_builtin`. Empty
/// layers (no file, no profile, no CLI override) also stay on
/// `fallback_builtin`, so headless runs and fresh-machine TTY runs keep the
/// exact previous baseline byte-for-byte.
///
/// Live wiring (p4 CTX-1119, shape a, rescoped by DEC-0109 CodeRabbit 1931):
/// `bitty init` stays a standalone pre-`Runtime` subcommand with its
/// line-prompt flow (no fullscreen TUI, no new IPC or threads) in the outer
/// terminal, which owns every visible pixel. The user-visible preview is the
/// per-step stdout echo from [`init_emit_preview_echo`], driven by
/// `InitPreview::current` and styled in the running preview theme. When
/// [`init_live_preview_enabled`] holds, the dispatch additionally builds a
/// wizard-owned headless preview `Runtime` from this baseline via
/// [`init_preview_runtime`] and pushes each `InitPreview::current` step
/// through the existing reload path as validation/producer state (no file
/// write until confirm, no visible effect on its own):
/// `config_reload::apply_live` (`config_reload.rs`) for the runtime half
/// plus the stashed `AppAdoption` taken via `take_app_adoption` for a future
/// headed owner through `TerminalApp::adopt_live_config`
/// (`terminal_app.rs`), reusing the `runtime_adopts` adopter list and the
/// `ReloadClass::Live` policy in `bitty-config`. Cancel/EOF rolls the
/// overlay back in memory (the echo stops with the abort message) and pushes
/// the baseline into the headless session again; the file write on confirm
/// stays the only persistence.
pub(crate) fn init_preview_baseline(
    args: &Args,
    env: &InitEnv<'_>,
) -> bitty_config::EffectiveConfig {
    if args.safe {
        return bitty_config::fallback_builtin();
    }
    let explicit =
        bitty_config::file::resolve_config_explicit(args.config_path.as_deref(), env.bitty_config);
    let probed = bitty_config::file::probe_config_path_with_platform_env(
        explicit.as_deref(),
        env.xdg_config_home,
        env.home,
        env.appdata,
        env.localappdata,
        &|path| path.exists(),
    );
    // CodeRabbit 1877: preserve the load error instead of discarding it
    // with `.ok()`. An existing file that fails to parse is user error the
    // real load will also reject, so fail closed to the fallback even when
    // another layer (e.g. --theme) is present — a theme-on-defaults preview
    // would otherwise hide the breakage. Missing files stay soft (None).
    let mut file_broken = false;
    let file_layer = probed.as_ref().and_then(|found| {
        if found.path.exists() {
            match bitty_config::file::load_user_layer(&found.path) {
                Ok(layer) => Some(layer),
                Err(_) => {
                    file_broken = true;
                    None
                }
            }
        } else {
            None
        }
    });
    if file_broken {
        return bitty_config::fallback_builtin();
    }
    let selector_request = file_layer
        .as_ref()
        .and_then(|layer| layer.plan.selector.as_ref())
        .map(|selector| selector.profile.clone());
    let cli_profile_request =
        bitty_config::file::resolve_profile_request(args.profile.as_deref(), env.bitty_profile);
    let profile_from_selector = cli_profile_request.is_none() && selector_request.is_some();
    let selector_dir = if profile_from_selector {
        probed
            .as_ref()
            .and_then(|found| found.path.parent())
            .map(|parent| parent.join(bitty_config::file::PROFILES_DIR_NAME))
    } else {
        None
    };
    let profile_request = cli_profile_request.or(selector_request);
    let mut profile_layers = Vec::new();
    if let Some(requested) = profile_request {
        let chain = match &selector_dir {
            Some(dir) => bitty_config::file::load_profile_chain_in_dir(&requested, dir),
            None => bitty_config::file::load_profile_chain_with_env(
                &requested,
                env.xdg_config_home,
                env.home,
                env.appdata,
                env.localappdata,
            ),
        };
        match chain {
            Ok(layers) => profile_layers = layers,
            Err(_) => return bitty_config::fallback_builtin(),
        }
    }
    let cli = crate::config_cli::cli_overrides_from_args(args);
    if file_layer.is_none() && profile_layers.is_empty() && cli.is_empty() {
        return bitty_config::fallback_builtin();
    }
    match bitty_config::file::resolve_effective_with_profiles(file_layer, profile_layers, &cli) {
        Ok(merged) => merged.effective,
        Err(_) => bitty_config::fallback_builtin(),
    }
}

/// Prompts the optional first-batch plugin selection (CTX-1132, #1913,
/// #2436).
///
/// The step lists three honest groups from the offline inventory:
/// **bundled** ids (the only selectable/installable-offline rows, from the
/// same source `plugin install <id>` uses), **installed** store-index ids
/// (already present locally, informational), and a bounded count of other
/// **official** catalog entries that need a network install (never fetched
/// here). The header names the limitation instead of implying the bundled
/// set is the full official catalog. A bundled id that is also installed is
/// shown once under the stronger bundled group.
///
/// On a live TTY the step renders a checkbox multi-select and runs
/// [`init_multiselect_key_loop`] under a cbreak guard (space toggles,
/// `j`/`k`/arrows move, Enter confirms, Esc cancels, no Enter needed to
/// toggle). Every other setup keeps the line loop and comma-separated
/// parsing byte-identical for scripted input (reprompt fail-closed, EOF
/// aborts, Esc cancels); `--yes` never reaches this prompt. Empty means
/// none. Offline-safe: no fetch, no consent, no secrets, no writes — the
/// read-only store index is the only filesystem access and a read failure
/// degrades to bundled-only with a bounded warning. Returns the selected ids
/// in bundled catalog order.
#[cfg(test)]
pub(crate) fn init_prompt_plugin_selection(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    history: &mut Vec<String>,
    color: bool,
    tty_interactive: bool,
    inventory: &InitPluginInventory,
) -> Result<Vec<String>, String> {
    let mut session_input = InitSessionInput::new(input);
    init_prompt_plugin_selection_with_input(
        &mut session_input,
        output,
        history,
        color,
        tty_interactive,
        inventory,
    )
}

pub(crate) fn init_prompt_plugin_selection_with_input(
    input: &mut InitSessionInput<'_>,
    output: &mut dyn std::io::Write,
    history: &mut Vec<String>,
    color: bool,
    tty_interactive: bool,
    inventory: &InitPluginInventory,
) -> Result<Vec<String>, String> {
    if inventory.bundled.is_empty() {
        let mut lines = vec![INIT_PLUGIN_PROMPT.to_string()];
        lines.extend(init_plugin_inventory_groups(inventory, &|_, id| {
            format!("    - {id}")
        }));
        lines.push(INIT_PLUGIN_NO_BUNDLED.to_string());
        let _ = writeln!(output, "\n{}", lines.join("\n"));
        let _ = output.flush();
        return Ok(Vec::new());
    }
    // Single-keypress checkbox selection when both ends are live TTYs
    // (Unix raw mode or the Windows console picker mode); piped runs and a
    // failed raw setup keep the line loop byte-identical.
    #[cfg(unix)]
    if tty_interactive {
        if let Some(_raw) = init_raw_guard() {
            // Ensure the frame starts at column 0 without adding an orphan
            // blank line that remains after the multiselect erases itself.
            let _ = write!(output, "\r");
            let _ = output.flush();
            return init_multiselect_key_loop(
                input,
                output,
                inventory,
                color,
                true,
                &mut |stdin_buf| init_stdin_poll_ready(stdin_buf, INIT_KEY_WAIT_MS),
            );
        }
    }
    #[cfg(windows)]
    if tty_interactive {
        if let Some(mut raw) = init_raw_guard() {
            let _ = write!(output, "\r");
            let _ = output.flush();
            return init_multiselect_key_loop_console(
                &mut raw,
                &mut input.pending.0,
                output,
                inventory,
                color,
                true,
            );
        }
    }
    let _ = (tty_interactive, color);
    let mut lines = vec![INIT_PLUGIN_PROMPT.to_string()];
    lines.extend(init_plugin_inventory_groups(inventory, &|_, id| {
        format!("    - {id}")
    }));
    lines.push(
        "Only bundled ids are selectable here; selections are recorded offline without fetching."
            .to_string(),
    );
    let _ = writeln!(output, "\n{}", lines.join("\n"));
    let _ = output.flush();
    init_ask(
        input,
        output,
        "Plugins [comma-separated bundled ids, empty for none]:",
        init_parse_plugins_answer,
        history,
    )
}

/// Prompts one yes/no opt-in gate (plugin-fetch and component-seed share this
/// shape; CTX-1132, #1913). Empty means no (fail-closed default).
fn init_prompt_yes_no(
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
    prompt: &str,
    history: &mut Vec<String>,
) -> Result<bool, String> {
    init_ask(input, output, prompt, init_parse_yes_no_answer, history)
}

/// [`run_init_subcommand`] over injected IO and environment. `input` is read
/// only by the interactive wizard; `output` receives prompts only. Writes go
/// to the resolved config path and diagnostics to stderr.
pub(crate) fn run_init_subcommand_with_io(
    args: &Args,
    env: &InitEnv<'_>,
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
) -> i32 {
    if !args.init_args.is_empty() {
        match init_shell_name_hint(&args.init_args) {
            Some(hint) => eprintln!("{hint}\n{}", init_usage()),
            None => eprintln!(
                "bitty init: unexpected argument '{}'\n{}",
                args.init_args[0],
                init_usage()
            ),
        }
        return 2;
    }
    // A mutating command never inherits the launch resolver's
    // warn-and-ignore treatment of an empty `--profile` (CTX-1404).
    if args.profile_value_missing {
        eprintln!(
            "bitty init: --profile needs a profile name\n{}",
            init_usage()
        );
        return 2;
    }
    // Validate every explicit value flag before touching the filesystem or
    // prompting: an invalid flag is a usage error, never a silent default.
    let overrides = match init_overrides_from_args(args) {
        Ok(overrides) => overrides,
        Err(message) => {
            eprintln!("bitty init: {message}\n{}", init_usage());
            return 2;
        }
    };
    // CTX-1404 init output mode. `--profile NAME` creates or refreshes one
    // named profile only and never touches the active selector; a bare init
    // writes the default profile plus the thin selector. `BITTY_PROFILE` is
    // a one-launch input and is deliberately NOT an output target.
    let init_profile = match args.profile.as_deref() {
        None => None,
        Some(raw) => {
            // A mutating command never treats an explicitly supplied blank
            // name as "absent" (the launch resolver's warn-and-ignore shape
            // would silently fall back to a bare init and overwrite the
            // default profile instead).
            match bitty_config::file::validate_profile_name(raw) {
                Ok(name) => Some(name),
                Err(err) => {
                    eprintln!("bitty init: {err}\n{}", init_usage());
                    return 2;
                }
            }
        }
    };
    let plugin_flags_present =
        args.init_plugins.is_some() || args.init_no_plugins || args.init_with_components.is_some();
    if args.init_migrate {
        if init_profile.is_some() {
            eprintln!(
                "bitty init: --migrate and --profile cannot be combined\n{}",
                init_usage()
            );
            return 2;
        }
        // Migration copies the legacy bytes verbatim; a value flag can never
        // apply. Refuse it instead of silently discarding a requested value
        // (#2349).
        let discarded = init_migrate_value_flags(&overrides);
        if !discarded.is_empty() {
            eprintln!(
                "bitty init: --migrate copies the legacy file verbatim and cannot apply {}\n{}",
                discarded.join(", "),
                init_usage()
            );
            return 2;
        }
        if plugin_flags_present {
            eprintln!(
                "bitty init: --migrate does not run plugin or component follow-ups\n{}",
                init_usage()
            );
            return 2;
        }
    }
    if init_profile.is_some() {
        // A custom selector path would put the profile directory somewhere
        // other than the user config root; keep named-profile writes
        // unambiguous and fail closed.
        if args
            .config_path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
            || env.bitty_config.is_some_and(|p| !p.trim().is_empty())
        {
            eprintln!(
                "bitty init: --profile with --config/BITTY_CONFIG is ambiguous; choose one target\n{}",
                init_usage()
            );
            return 2;
        }
        if plugin_flags_present {
            eprintln!(
                "bitty init: --profile does not run plugin or component follow-ups\n{}",
                init_usage()
            );
            return 2;
        }
    }
    // BITTY_CONFIG env participates exactly like --config (CLI wins), same
    // as the `config` subcommand and startup.
    let explicit =
        bitty_config::file::resolve_config_explicit(args.config_path.as_deref(), env.bitty_config);
    let target = match bitty_config::file::probe_config_path_with_platform_env(
        explicit.as_deref(),
        env.xdg_config_home,
        env.home,
        env.appdata,
        env.localappdata,
        &|path| path.exists(),
    ) {
        Some(probed) => probed.path,
        None => {
            eprintln!(
                "bitty init: no config root ($XDG_CONFIG_HOME, %APPDATA%, $HOME, or %LOCALAPPDATA% unset)"
            );
            return 2;
        }
    };
    if args.init_migrate {
        return run_init_migrate(&target, args.init_force);
    }
    let profile_dir = target
        .parent()
        .map(|parent| parent.join(bitty_config::file::PROFILES_DIR_NAME))
        .unwrap_or_else(|| std::path::PathBuf::from(bitty_config::file::PROFILES_DIR_NAME));
    let default_profile = profile_dir.join(format!("{DEFAULT_PROFILE_NAME}.lua"));
    let profile_target = match &init_profile {
        Some(name) => profile_dir.join(format!("{name}.lua")),
        None => default_profile.clone(),
    };
    let profile_mode = init_profile.is_some();
    // Single-keypress navigation needs both ends live: a TTY stdin for
    // immediate keys plus a TTY stdout for in-place repaints (#2136, reused
    // by the plugin multi-select). Anything else keeps the line loop.
    let stdout_is_tty = std::io::stdout().is_terminal();
    let tty_interactive = env.stdin_is_tty && stdout_is_tty;
    // Existing color convention only (no new flag): any shared
    // `--no-color` (set in lockstep for a pre-word flag), `NO_COLOR`,
    // or `TERM=dumb` disables init list colors.
    let no_color = args.doctor_no_color
        || args.list_no_color
        || args.inspect_no_color
        || args.dev_no_color
        || args.plugin_no_color
        || args.component_no_color;
    let color = init_color_enabled(no_color);
    // First-class presets seed a deterministic profile without prompting;
    // every other name keeps the generated-defaults flow below. `--yes` is
    // accepted with a preset but changes nothing (the seed is already fixed).
    let init_preset = init_profile.as_deref().and_then(InitProfilePreset::parse);
    // Effective `$SHELL` seed for the interactive wizard (CTX-1755): `$SHELL`
    // wins, else the host platform default. Hoisted out of the answers chain so
    // the shell-init handoff below reads the same value instead of re-deriving
    // it from `env.shell` (review nit 4).
    let mut effective_shell: Option<String> = None;
    // The wizard's Enter answer when the platform probe failed and no seed
    // resolved: its menu still ends with the platform fallback, which is
    // bitty#3048 itself. Remembered so that answer can be dropped below.
    let mut unresolved_menu_default: Option<String> = None;
    // The probe-resolved host default (Windows PowerShell 7/5.1, `cmd.exe`).
    // Accepting it must not pin a version-specific path into `terminal.shell`:
    // leaving the leaf unset keeps the platform chain live, so a later
    // `winget install --id Microsoft.PowerShell` upgrade is picked up on the
    // next start instead of a stale 5.1 path being frozen into the profile.
    let mut platform_menu_default: Option<String> = None;
    // The wizard's own menu predicate, bound once so "the answer was the menu
    // default" is decided from the same source the menu was built from. On
    // Windows a bare candidate name is resolved on `PATH` (the menu offers
    // `pwsh.exe`/`cmd.exe`/`wsl.exe`), never against the current directory.
    let shell_exists: fn(&str) -> bool = init_shell_exists;
    // Shared input wrapper so unread bytes from a Windows `ReadConsoleW`
    // refill survive across consecutive pickers and into follow-up line
    // prompts (bitty#3314).
    let mut session_input = InitSessionInput::new(input);
    let mut answers = if let Some(preset) = init_preset {
        let mut answers = init_preset_answers(preset);
        init_apply_overrides(&mut answers, &overrides);
        answers
    } else if args.init_yes {
        let mut answers = init_yes_defaults(env.shell);
        init_apply_overrides(&mut answers, &overrides);
        // Warn when $SHELL existed but was unusable, so the omission is
        // never silent (the written file simply leaves `shell` unset and
        // startup falls back to /bin/sh).
        let raw = env.shell.map(str::trim).unwrap_or_default();
        if !raw.is_empty() && answers.shell.is_none() {
            eprintln!("bitty init: ignoring unusable $SHELL {raw:?}; leaving shell unset");
        }
        answers
    } else {
        // Fail closed instead of blocking on a pipe that will never answer.
        if !env.stdin_is_tty {
            eprintln!(
                "bitty init: stdin is not a terminal; re-run with --yes (and value flags) for non-interactive defaults\n{}",
                init_usage()
            );
            return 2;
        }
        // Live preview (phase 2 of #1806, seeded p3 CTX-1071, per-step live p4
        // CTX-1119, stdout echo DEC-0109, cursor theme preview #2435): on a
        // TTY the wizard overlays each answer onto an in-memory preview seeded
        // from the loaded effective config (`init_preview_baseline`:
        // `CLI > file > profile > defaults`, else the shipped fallback) and
        // echoes the running appearance preview to stdout after each step (the
        // user-visible half, styled in the running preview theme when color
        // allows). The theme step additionally previews the entry under the
        // cursor per frame through `InitThemePreview`. Both ends must be live
        // TTYs (#2435): a piped stdout is not a preview surface, so the
        // overlay, echoes, and the themed strip are skipped entirely and the
        // wizard keeps its prompts-only output. The user file is never written
        // until confirm below; cancel/EOF rolls the overlay back and returns 1
        // with nothing written. Piped/non-TTY stays preview-free (nothing to
        // see). When `init_live_preview_enabled` holds, the wizard additionally
        // owns a headless preview `Runtime` built from the baseline and pushes
        // each overlay per step through the reload `apply_live` path as
        // validation/producer state (no visible effect on its own, fail-soft
        // without a live display path); headless, safe, and piped modes keep
        // the in-memory-plus-echo behavior unchanged.
        let mut preview =
            tty_interactive.then(|| InitPreview::enabled(init_preview_baseline(args, env)));
        let mut live_runtime = if init_live_preview_enabled(args, env, stdout_is_tty) {
            preview
                .as_ref()
                .and_then(|active| init_preview_runtime(active.baseline()))
        } else {
            None
        };
        // The host platform default (Windows only) is the last seed before
        // the menu's platform fallback. An unresolved probe is warned about —
        // on the injected writer, so the dispatch test can pin the line — and
        // leaves the wizard with no seed: its menu default is then a shell
        // this host never resolved, which `unresolved_menu_default` records
        // so the answer is dropped after the wizard (#3048).
        let platform_default = env
            .platform_shell
            .unwrap_or(&init_platform_default_shell as &dyn Fn() -> _);
        match init_effective_shell_env_for_host(env.shell, platform_default) {
            Ok(shell) => {
                // Record the probe answer only when `$SHELL` was not the
                // seed; an explicit environment shell stays the user's choice.
                if env
                    .shell
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .is_none()
                {
                    platform_menu_default = shell.clone();
                }
                effective_shell = shell;
            }
            Err(err) => {
                let _ = writeln!(output, "{}", init_unresolved_platform_shell_warning(&err));
                let _ = output.flush();
                unresolved_menu_default = init_shell_candidates(None, &shell_exists)
                    .into_iter()
                    .next();
            }
        }
        match run_init_interactive_with_preview_session(
            &mut session_input,
            output,
            effective_shell.as_deref(),
            &shell_exists,
            &overrides,
            color,
            preview.as_mut(),
            live_runtime.as_mut(),
            tty_interactive,
        ) {
            Ok(answers) => answers,
            Err(message) => {
                eprintln!("{message}");
                return 1;
            }
        }
    };
    if let Some(menu_default) = unresolved_menu_default.as_deref() {
        // Unresolved platform probe (Windows only in production): the warning
        // just promised no `terminal.shell` unless the user types one, so an
        // Enter on the menu's synthesized default must not become
        // `shell = "cmd.exe"`/`"/bin/sh"` (#3048). A path the user typed is
        // kept verbatim.
        if answers.shell.as_deref() == Some(menu_default) {
            answers.shell = None;
        }
    }
    if let Some(menu_default) = platform_menu_default.as_deref() {
        // Accepting the detected host shell records "use the platform chain",
        // not that one binary path: the chain re-resolves on every start, so
        // installing PowerShell 7 after `bitty init` upgrades the default
        // without the user editing the profile (bitty#3310). Choosing any
        // other entry (or typing a path) is still written verbatim.
        if answers.shell.as_deref() == Some(menu_default) {
            answers.shell = None;
        }
    }
    // CTX-1132 (#1913) follow-up decisions (no filesystem writes yet):
    // plugin selection, fetch opt-in, component opt-in, shell-init print.
    // Prompts fail closed (EOF/cancel/too many invalid -> exit 1, nothing
    // written); `--yes` takes flag values or offline-safe defaults without
    // prompting. Offline contract: no network/secrets here, only decisions.
    // A named-profile write is configuration-only: no plugin selection,
    // fetch consent, component install, or shell-init handoff.
    let followups_allowed = !profile_mode;
    let mut followup_history: Vec<String> = Vec::new();
    let plugin_ids: Vec<String> = if !followups_allowed {
        Vec::new()
    } else if let Some(list) = overrides.plugins.clone() {
        list
    } else if args.init_yes {
        Vec::new()
    } else {
        // Read-only discovery happens only when the step actually runs:
        // `--yes`, explicit `--plugins`/`--no-plugins`, and named-profile
        // writes never touch the local store.
        let inventory = init_plugin_inventory_for_env(env);
        match init_prompt_plugin_selection_with_input(
            &mut session_input,
            output,
            &mut followup_history,
            color,
            tty_interactive,
            &inventory,
        ) {
            Ok(ids) => ids,
            Err(message) => {
                eprintln!("{message}");
                return 1;
            }
        }
    };
    let fetch_approved: bool = if plugin_ids.is_empty() {
        false
    } else if args.init_yes {
        // `--yes` honors per-plugin consent (same as `plugin install --yes`).
        true
    } else {
        match init_prompt_yes_no(
            &mut session_input,
            output,
            "Install selected plugins now (grant capabilities)? [y/N]:",
            &mut followup_history,
        ) {
            Ok(approved) => approved,
            Err(message) => {
                eprintln!("{message}");
                return 1;
            }
        }
    };
    let with_components: bool = if plugin_ids.is_empty() {
        false
    } else if let Some(value) = overrides.with_components {
        value
    } else if args.init_yes {
        false
    } else {
        match init_prompt_yes_no(
            &mut session_input,
            output,
            "Print install hints for missing native extensions of selected plugins? [y/N]:",
            &mut followup_history,
        ) {
            Ok(approved) => approved,
            Err(message) => {
                eprintln!("{message}");
                return 1;
            }
        }
    };
    let print_shell_init: bool = followups_allowed && overrides.print_shell_init.unwrap_or(true);
    let profile_content = match init_preset {
        Some(InitProfilePreset::Minimal) => render_minimal_profile_lua(&answers, &overrides),
        _ => render_init_lua(&answers),
    };
    let selector_content = render_selector_lua(DEFAULT_PROFILE_NAME);
    // Preflight before preview or mutation. A complete legacy `init.lua` is
    // never silently overwritten or reinterpreted, even with `--force`;
    // migration is the explicit path. Existing profile-backed files still
    // obey the ordinary `--force` overwrite rule.
    if !profile_mode && target.exists() {
        let is_selector = match bitty_config::file::load_user_layer(&target) {
            Ok(layer) => layer.plan.selector.is_some(),
            Err(_) => false,
        };
        if !is_selector {
            eprintln!(
                "bitty init: '{}' exists and is not a profile selector; a legacy configuration is never replaced implicitly. Run `bitty init --migrate` to migrate it explicitly, or `bitty init --profile NAME` to create a named profile without activation.",
                target.display()
            );
            return 2;
        }
    }
    let selector_exists = !profile_mode && target.exists();
    let profile_exists = profile_target.exists();
    if !args.init_force && (selector_exists || profile_exists) {
        let existing = if selector_exists {
            &target
        } else {
            &profile_target
        };
        eprintln!(
            "bitty init: '{}' already exists (re-run with --force to overwrite; a .bak backup is kept)",
            existing.display()
        );
        return 2;
    }
    // Visible preview: show the exact pending files before write.
    // Print-only (no confirm prompt); abort/refusal paths return above, so
    // this runs only on the commit path. Plain header (no color): the wizard
    // `color` only styles option lists, and plain keeps piped output
    // greppable. The selector is printed last so the recap still ends with
    // the entry file the user edits.
    let _ = writeln!(
        output,
        "\n  (pending {} — about to be written)",
        profile_target.display()
    );
    let _ = write!(output, "{profile_content}");
    if !profile_mode {
        let _ = writeln!(output, "\n  (pending init.lua — about to be written)");
        let _ = write!(output, "{selector_content}");
    }
    let _ = output.flush();
    let profile_outcome =
        match write_init_config(&profile_target, &profile_content, args.init_force) {
            Ok(outcome) => outcome,
            Err(InitWriteError::Refused(message)) => {
                eprintln!("{message}");
                return 2;
            }
            Err(InitWriteError::Io(message)) => {
                eprintln!("{message}");
                return 1;
            }
        };
    if profile_outcome.updated {
        match &profile_outcome.backup {
            Some(backup) => println!(
                "bitty init: backed up existing profile to '{}'",
                backup.display()
            ),
            None => println!("bitty init: replaced existing profile"),
        }
    }
    let selector_outcome = if profile_mode {
        None
    } else {
        match write_init_config(&target, &selector_content, args.init_force) {
            Ok(outcome) => {
                if outcome.updated {
                    match &outcome.backup {
                        Some(backup) => println!(
                            "bitty init: backed up existing config to '{}'",
                            backup.display()
                        ),
                        None => println!("bitty init: replaced existing config"),
                    }
                }
                Some(outcome)
            }
            Err(InitWriteError::Refused(message)) => {
                eprintln!("{message}");
                eprintln!(
                    "bitty init: profile '{}' was written; run `bitty config profile use {DEFAULT_PROFILE_NAME}` after resolving the selector",
                    profile_outcome.path.display()
                );
                return 2;
            }
            Err(InitWriteError::Io(message)) => {
                eprintln!("{message}");
                eprintln!(
                    "bitty init: profile '{}' was written but is not active; resolve the selector, then run `bitty config profile use {DEFAULT_PROFILE_NAME}`",
                    profile_outcome.path.display()
                );
                return 1;
            }
        }
    };
    {
        let shell = answers
            .shell
            .as_deref()
            .map_or("(default)".to_string(), |s| format!("\"{s}\""));
        let keymaps = match answers.key_preset {
            InitKeyPreset::Default => "default (shipped)".to_string(),
            InitKeyPreset::Vim => format!(
                "vim ({} explicit entries)",
                bitty_config::keymap::DEFAULT_KEYMAPS.len()
            ),
        };
        if let Some(preset) = init_preset {
            if matches!(preset, InitProfilePreset::Minimal) {
                println!(
                    "bitty init: seeded preset 'minimal' profile '{}' (theme=\"{}\"; values not set by flags use shipped defaults)",
                    profile_outcome.path.display(),
                    answers.theme,
                );
            } else {
                println!(
                    "bitty init: seeded preset '{}' profile '{}' (theme=\"{}\", font={} {}pt, \
                         scrollback={}, close_confirm={}, keymaps={keymaps}); the active selector was not changed",
                    preset.name(),
                    profile_outcome.path.display(),
                    answers.theme,
                    answers.font_family,
                    answers.font_size,
                    answers.scrollback,
                    answers.close_confirm.as_str(),
                );
            }
            println!(
                "bitty init: activate explicitly with `bitty config profile use {}`",
                preset.name()
            );
        } else {
            match &selector_outcome {
                Some(selector) => println!(
                    "bitty init: wrote profile '{}' and selector '{}' (theme=\"{}\", shell={shell}, font={} {}pt, \
                         scrollback={}, close_confirm={}, keymaps={keymaps})",
                    profile_outcome.path.display(),
                    selector.path.display(),
                    answers.theme,
                    answers.font_family,
                    answers.font_size,
                    answers.scrollback,
                    answers.close_confirm.as_str(),
                ),
                None => println!(
                    "bitty init: wrote profile '{}/{}.lua' (theme=\"{}\", shell={shell}, font={} {}pt, \
                         scrollback={}, close_confirm={}, keymaps={keymaps}); the active selector was not changed",
                    profile_outcome.path.parent().map_or_else(
                        || "(config root)".to_string(),
                        |parent| parent.display().to_string()
                    ),
                    init_profile.as_deref().unwrap_or(DEFAULT_PROFILE_NAME),
                    answers.theme,
                    answers.font_family,
                    answers.font_size,
                    answers.scrollback,
                    answers.close_confirm.as_str(),
                ),
            }
            if profile_mode {
                println!(
                    "bitty init: activate explicitly with `bitty config profile use {}`",
                    init_profile.as_deref().unwrap_or(DEFAULT_PROFILE_NAME)
                );
            } else {
                println!(
                    "bitty init: defaults live in the profile; add overrides to '{}'",
                    target.display()
                );
                println!(
                    "bitty init: seed a ready-made profile with `bitty init --profile minimal|dark|light`"
                );
            }
        }
        println!("bitty init: validate any time with `bitty config check`");
        // CTX-1132 (#1913) follow-up commits (after the config write, so a
        // config refusal writes nothing at all, preserving --yes
        // idempotence). All offline-safe: plugin records without fetching,
        // per-plugin consent only on explicit opt-in, component hints
        // only (never silent fetch), shell-init printed (never evaled).
        if !plugin_ids.is_empty() {
            let state_path = match crate::plugin::init_plugin_state_path_with_platform_env(
                args.config_path.as_deref(),
                env.bitty_config,
                env.xdg_config_home,
                env.home,
                env.appdata,
                env.localappdata,
            ) {
                Ok(path) => Some(path),
                Err(message) => {
                    eprintln!(
                        "bitty init: {message} (plugin queue skipped; re-run `bitty plugin install <id>` later)"
                    );
                    None
                }
            };
            if let Some(state_path) = state_path {
                match crate::plugin::init_record_bundled_offline(&state_path, &plugin_ids) {
                    Ok(recorded) => {
                        if recorded > 0 {
                            let _ = writeln!(
                                output,
                                "bitty init: recorded {} plugin{} offline (disabled, no fetch)",
                                recorded,
                                if recorded == 1 { "" } else { "s" },
                            );
                        } else {
                            let _ = writeln!(
                                output,
                                "bitty init: plugins already recorded (nothing new)"
                            );
                        }
                        let _ = output.flush();
                    }
                    Err(message) => {
                        eprintln!(
                            "bitty init: {message} (re-run `bitty plugin install <id>` later)"
                        );
                    }
                }
                if fetch_approved {
                    for id in &plugin_ids {
                        match crate::plugin::init_install_bundled_with_consent(
                            &state_path,
                            id,
                            args.init_yes,
                            &mut session_input,
                            output,
                        ) {
                            Ok(summary) => {
                                let _ = writeln!(output, "bitty init: {summary}");
                                let _ = output.flush();
                            }
                            Err(message) => {
                                let _ = writeln!(
                                    output,
                                    "bitty init: {message} (kept offline record; re-run `bitty plugin install {id}` later)"
                                );
                                let _ = output.flush();
                            }
                        }
                    }
                } else {
                    let _ = writeln!(
                        output,
                        "bitty init: skipped fetching (offline record kept; re-run `bitty plugin install <id>` to grant)"
                    );
                    let _ = output.flush();
                }
            }
        }
        if with_components && !plugin_ids.is_empty() {
            let mut declared: Vec<String> = Vec::new();
            for id in &plugin_ids {
                for component in init_bundled_plugin_components(id) {
                    if !declared.iter().any(|seen| seen == &component) {
                        declared.push(component);
                    }
                }
            }
            if declared.is_empty() {
                let _ = writeln!(
                    output,
                    "bitty init: no selected plugin declares native extensions; no hints to print"
                );
            } else {
                for component in &declared {
                    let _ = writeln!(output, "{}", init_missing_component_hint(component));
                }
            }
            let _ = output.flush();
        }
        if print_shell_init {
            // The hint prints whenever a shell can be detected, through the
            // same injected writer as the rest of the follow-up output, so a
            // dispatch test can observe both branches. A shell with no
            // `CompletionShell` (e.g. cmd.exe) prints nothing: the installer
            // has no line for it and the old bash fallback was wrong. The
            // fallback is `effective_shell`, the seeded value, not `$SHELL`.
            if let Some(detected) =
                init_detect_shell_for_handoff(answers.shell.as_deref(), effective_shell.as_deref())
            {
                let line = init_shell_init_line(&detected);
                let source_hint = init_shell_source_hint(&detected);
                let _ = writeln!(
                    output,
                    "bitty init: wire Tab completion + prompt hooks with `{line}`{source_hint} (detected shell: {detected}; `bitty shell-init --help` lists all five)"
                );
            }
            let _ = output.flush();
        }
        if let Some(hint) =
            init_powershell_upgrade_hint(answers.shell.as_deref(), effective_shell.as_deref())
        {
            let _ = writeln!(output, "{hint}");
            let _ = output.flush();
        }
        0
    }
}
