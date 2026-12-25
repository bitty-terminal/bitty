//! User config-file loading and `bitty config` handling (CTX-0148, DEC-0011).

use crate::cli::{Args, ConfigCommand, help_text};

// ---------------------------------------------------------------------------
// User config-file loading (CTX-0148 Lua via bitty-lua sandbox, DEC-0011)
// ---------------------------------------------------------------------------

/// Owned result of loading the effective user configuration.
///
/// `source` is `"cli"` when `--theme` overrode, `"file"` when the config file
/// provided the theme, `"profile"` when the named profile provided it, else
/// `"default"`. The resolved `theme` preset is the single `bitty-config`
/// registry entry the window renders.
pub(crate) struct AppConfig {
    /// Merged effective config (`CLI > file > profile > defaults`).
    pub(crate) effective: bitty_config::EffectiveConfig,
    /// Config file path that was used, if any.
    pub(crate) file_path: Option<std::path::PathBuf>,
    /// Requested profile name (`--profile` over `BITTY_PROFILE`), if any.
    pub(crate) profile_name: Option<String>,
    /// Profile file path that was used, if any.
    pub(crate) profile_path: Option<std::path::PathBuf>,
    /// User-facing theme identity for titles, inspection, and logs
    /// (`bitty-dark`, `local:sunset`).
    pub(crate) theme_name: String,
    /// How the theme resolved (Default/Named/FallbackUnknown). A local
    /// selection reports `Named`.
    pub(crate) resolution: bitty_config::theme::ThemeResolution,
    /// `"cli"` / `"file"` / `"profile"` / `"default"`: which layer won the theme.
    pub(crate) source: &'static str,
}

/// Whether the startup palette resolves a dual `appearance.theme` to its
/// light half (CTX-0951 NEEDS-FIX, issue #1669).
///
/// Maps the cold-path [`bitty_platform::query_system_appearance`] signal:
/// `Light` → `true`, `Dark`/`Unknown` → `false` (dark-first default, matching
/// `EffectiveConfig::effective_theme`). The query degrades to `Unknown` on
/// every platform in this slice (no native portal/AppKit/registry seam yet),
/// so startup stays dark-first until those seams land; live `ThemeChanged`
/// events drive later swaps via `Runtime::apply_system_appearance`.
pub(crate) fn startup_prefer_light() -> bool {
    matches!(
        bitty_platform::query_system_appearance(),
        bitty_platform::SystemAppearance::Light
    )
}

/// Resolved configuration bundle behind startup and `config check`.
pub(crate) struct LoadedConfig {
    /// Merged effective config.
    pub(crate) merged: bitty_config::MergedConfig,
    /// Probed user file (explicit or default), if a root exists.
    pub(crate) probed: Option<bitty_config::file::ProbedConfig>,
    /// Requested profile name (`--profile` over `BITTY_PROFILE`), if any.
    pub(crate) profile_name: Option<String>,
    /// Profile file that was loaded, if any.
    pub(crate) profile_path: Option<std::path::PathBuf>,
    /// Whether the probed user file contributed a layer (startup salvage may
    /// have dropped it entirely).
    pub(crate) file_loaded: bool,
    /// Bounded startup diagnostics (table salvage is startup-only; migration
    /// diagnostics such as a dropped retired `keymaps[].action` ride both
    /// paths so `config check` explains them).
    pub(crate) diagnostics: StartupDiagnostics,
}

/// How the shared loader treats invalid external configuration (CTX-1490).
///
/// `Strict` is every diagnostic caller (`config check`, `doctor`, live
/// reload): the first invalid part rejects the load with its exact error.
/// `Startup` is the app-start path only: invalid top-level elements are
/// ignored, remaining valid layers are kept, and the process continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadMode {
    /// Reject the load on the first invalid part.
    Strict,
    /// Ignore only invalid parts; startup always continues.
    Startup,
}

/// Maximum startup diagnostic lines printed (CTX-1490).
///
/// Diagnostics are one line per invalid element; the bound keeps a pathological
/// config (many broken tables across a profile chain) from flooding stderr.
/// `bitty config check` still reports every failure in full.
const MAX_STARTUP_DIAGNOSTICS: usize = 8;

/// Maximum bytes of the embedded validation detail in one startup diagnostic.
///
/// A single config string leaf is bounded at 2,048 bytes and some validation
/// messages quote it back; truncating the detail keeps each line bounded while
/// preserving the path, field, and fallback suffix.
const MAX_STARTUP_DETAIL_BYTES: usize = 1024;

/// Truncates an error detail on a character boundary (never mid-codepoint).
fn bounded_detail(text: &str) -> &str {
    if text.len() <= MAX_STARTUP_DETAIL_BYTES {
        return text;
    }
    let mut end = MAX_STARTUP_DETAIL_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Bounded startup diagnostics collected while external layers are salvaged.
#[derive(Debug, Default)]
pub(crate) struct StartupDiagnostics {
    /// Rendered diagnostic lines, at most [`MAX_STARTUP_DIAGNOSTICS`].
    lines: Vec<String>,
    /// Reserved deny-overlay summary (CTX-1490 review): always rendered, even
    /// when the element-line cap is full.
    summary: Option<String>,
    /// Diagnostics dropped by the bound.
    suppressed: usize,
}

impl StartupDiagnostics {
    /// Records one diagnostic, keeping the output bounded.
    fn push(&mut self, line: String) {
        if self.lines.len() < MAX_STARTUP_DIAGNOSTICS {
            self.lines.push(line);
        } else {
            self.suppressed += 1;
        }
    }

    /// Records the deny-overlay summary in a reserved slot.
    ///
    /// The summary is always rendered: when the element-line cap is already
    /// full, the last element line makes room (counted as suppressed), so the
    /// operator always sees why security-sensitive surfaces were denied.
    fn set_summary(&mut self, summary: String) {
        if self.lines.len() >= MAX_STARTUP_DIAGNOSTICS {
            self.lines.pop();
            self.suppressed += 1;
        }
        self.summary = Some(summary);
    }

    /// Records one `(path, field, error)` entry per dropped config element.
    fn extend_salvage(
        &mut self,
        source: &bitty_config::ConfigSource,
        diagnostics: &[bitty_config::file::SalvageDiagnostic],
    ) {
        for diagnostic in diagnostics {
            self.push(format!(
                "bitty: warning: ignoring '{}' in '{}': {}; ignored; using defaults and remaining layers",
                diagnostic.field,
                source_label(source),
                bounded_detail(&diagnostic.message)
            ));
        }
    }

    /// Records a whole external layer that could not be salvaged.
    fn push_layer(
        &mut self,
        kind: &str,
        path: &std::path::Path,
        error: &bitty_config::ConfigError,
    ) {
        let error = error.to_string();
        let detail = bounded_detail(&error);
        self.push(format!(
            "bitty: warning: ignoring invalid {kind} '{}': {detail}; ignored; using defaults and remaining layers",
            path.display()
        ));
    }

    /// Renders the bounded diagnostic block for stderr.
    fn render(&self) -> Option<String> {
        if self.lines.is_empty() && self.summary.is_none() {
            return None;
        }
        let mut out = self.lines.join("\n");
        if let Some(summary) = &self.summary {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(summary);
        }
        if self.suppressed > 0 {
            out.push_str(&format!(
                "\nbitty: warning: {} more configuration diagnostics suppressed (run 'bitty config check' for the full list)",
                self.suppressed
            ));
        }
        Some(out)
    }
}

/// Displays the source file for a salvage diagnostic (never file contents).
fn source_label(source: &bitty_config::ConfigSource) -> String {
    source
        .path
        .clone()
        .unwrap_or_else(|| String::from("(built-in layer)"))
}

/// Security-sensitive configuration elements denied after startup salvage
/// (CTX-1490 review finding 1).
///
/// A dropped element must never resurrect a more-permissive value from a lower
/// layer. Table-level salvage records only the dropped element; a whole-layer
/// drop denies every element the vanished layer might have restricted.
///
/// `keymaps` is intentionally absent: dropping it resolves to the shipped
/// default map and grants no capability. Plugin-suggested bindings are
/// published by the plugin host at runtime, not by a config layer, so this
/// overlay neither adds nor re-enables one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SafeDeny {
    /// No configured plugin is enabled or activated.
    plugins: bool,
    /// Transcript/command capture stays off.
    history: bool,
    /// Middle/right button actions resolve to `none`.
    mouse_buttons: bool,
    /// No decoration background-image root is approved.
    background_image_roots: bool,
}

impl SafeDeny {
    /// Records the security-sensitive elements dropped by table-level salvage.
    fn record_salvage(&mut self, diagnostics: &[bitty_config::file::SalvageDiagnostic]) {
        for diagnostic in diagnostics {
            match diagnostic.field.as_str() {
                "plugins" => self.plugins = true,
                "history" => self.history = true,
                "mouse" => self.mouse_buttons = true,
                // Any dropped decoration table could have carried the root
                // allowlist; deny image roots even when the failing leaf was
                // geometric.
                "decoration" => self.background_image_roots = true,
                _ => {}
            }
        }
    }

    /// A whole external layer vanished, so every security-sensitive element it
    /// might have restricted is denied for this launch.
    fn deny_all_sensitive(&mut self) {
        self.plugins = true;
        self.history = true;
        self.mouse_buttons = true;
        self.background_image_roots = true;
    }

    /// Whether any element is denied.
    fn is_empty(&self) -> bool {
        !(self.plugins || self.history || self.mouse_buttons || self.background_image_roots)
    }

    /// Applies the most restrictive value for every denied element.
    ///
    /// Runs after the normal merge and before validation/installation, so a
    /// lower layer can never re-enable the element for this launch.
    fn apply(&self, effective: &mut bitty_config::EffectiveConfig) {
        if self.plugins {
            // Deny-all: no configured plugin is enabled. The config layer has
            // no runtime activation consumer, so this is the configuration
            // deny surface, not a claim that a plugin process was stopped.
            effective.plugins.clear();
        }
        if self.history {
            effective.history.capture.transcript = false;
            effective.history.capture.commands = false;
        }
        if self.mouse_buttons {
            effective.mouse.right = bitty_config::MouseButtonBinding::None;
            effective.mouse.middle = bitty_config::MouseButtonBinding::None;
        }
        if self.background_image_roots {
            // No approved root: the decoration loader keeps its
            // deny-by-default posture even if a lower layer granted one.
            effective.decoration.background_image_roots = None;
            // Every configured image shares that root policy. A surviving
            // lower-layer path would make `Runtime::new` reject the whole
            // config and abort startup (CTX-1490 review blocker), so clear
            // the global, window, and per-view images with the roots.
            effective.decoration.background_image = None;
            effective.window.background_image = None;
            for view in &mut effective.views {
                view.overrides.background_image = None;
            }
        }
    }

    /// One bounded diagnostic naming the denied surfaces.
    fn summary(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if self.plugins {
            parts.push("plugins disabled");
        }
        if self.history {
            parts.push("history capture off");
        }
        if self.mouse_buttons {
            parts.push("mouse buttons none");
        }
        if self.background_image_roots {
            parts.push("background images disabled");
        }
        Some(format!(
            "bitty: warning: configuration salvage disabled security-sensitive settings for this launch: {}; lower layers cannot re-enable them",
            parts.join(", ")
        ))
    }
}

/// A config-load failure plus whether the first-start fallback may absorb it.
///
/// Only a *present* user config file or profile that cannot be loaded or merged
/// is recoverable (`recoverable`): startup drops that layer and keeps the rest.
/// Explicitly missing `--config`/`BITTY_CONFIG` paths, missing or invalid
/// profile selections, CLI usage errors, and an invalid built-in plan stay
/// fail-closed (`fatal`), matching `lua-and-xdg.md` §Layers.
#[derive(Debug)]
pub(crate) struct LoadFailure {
    /// User-facing message; unchanged from the pre-fallback behavior.
    pub(crate) message: String,
    /// True only for a present-but-unusable external configuration layer.
    fallback_allowed: bool,
    /// Typed module loader refusal when this failure came from
    /// `E_CONFIG_MODULE_*`. Carried so `config check`, `doctor`, and reload
    /// each report the contract's typed record instead of only flattened text.
    module: Option<Box<bitty_config::ConfigModuleDiagnostic>>,
    /// Dotted field path when the failure is field-scoped (validation,
    /// undeclared key, merge conflict, policy override). Carried so the reload
    /// result can name the rejected path structurally (bitty#2927) instead of
    /// only inside the rendered message.
    field: Option<String>,
}

impl LoadFailure {
    /// A present external layer is unusable; startup drops it and continues.
    pub(crate) fn recoverable(message: String) -> Self {
        Self {
            message,
            fallback_allowed: true,
            module: None,
            field: None,
        }
    }

    /// Missing input, usage error, profile selection, or internal defect.
    fn fatal(message: String) -> Self {
        Self {
            message,
            fallback_allowed: false,
            module: None,
            field: None,
        }
    }

    /// A classified configuration error, carrying its typed module refusal
    /// (if any) and field path alongside the rendered message.
    fn config_error(
        message: String,
        error: &bitty_config::ConfigError,
        fallback_allowed: bool,
    ) -> Self {
        Self {
            message,
            fallback_allowed,
            module: error.module_diagnostic().cloned().map(Box::new),
            field: error.field().map(str::to_string),
        }
    }

    /// The typed module loader refusal behind this failure, if any.
    pub(crate) fn module_diagnostic(&self) -> Option<&bitty_config::ConfigModuleDiagnostic> {
        self.module.as_deref()
    }

    /// The dotted field path when the failure is field-scoped.
    pub(crate) fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    /// Split into the rendered message and the typed module record, for the
    /// reload result which carries both.
    pub(crate) fn into_parts(self) -> (String, Option<Box<bitty_config::ConfigModuleDiagnostic>>) {
        (self.message, self.module)
    }

    fn into_message(self) -> String {
        self.message
    }
}

impl From<String> for LoadFailure {
    fn from(message: String) -> Self {
        // Injected resolvers and the local-theme adapter speak plain strings;
        // they carry no typed module record. A string-only path is only ever a
        // present-but-unusable external layer (the resolvers that own the
        // fatal cases return `LoadFailure` directly), so the default stays
        // recoverable rather than silently becoming fail-closed.
        Self::recoverable(message)
    }
}

/// Attributes a merge failure to the layer that actually caused it.
///
/// `user_file_causal` is the outcome of re-merging without the user layer:
/// when that re-merge succeeds, the user file's contribution is what makes
/// the combined config invalid, so first start may fall back. When it still
/// fails, a profile or CLI layer owns the error and startup stays
/// fail-closed (CTX-1339 review finding: file presence alone is not causal).
fn classify_merge_failure(
    err: &bitty_config::ConfigError,
    user_path: Option<&std::path::Path>,
    profile_path: Option<&std::path::Path>,
    user_file_causal: bool,
) -> LoadFailure {
    if user_file_causal {
        if let Some(path) = user_path {
            return LoadFailure::config_error(
                format!("bitty: invalid config '{}': {err}", path.display()),
                err,
                true,
            );
        }
    }
    if let Some(path) = profile_path {
        return LoadFailure::config_error(
            format!("bitty: invalid profile '{}': {err}", path.display()),
            err,
            false,
        );
    }
    LoadFailure::config_error(format!("bitty: invalid --theme: {err}"), err, false)
}

/// Builds the single CLI override input from parsed [`Args`] (CTX-0180).
///
/// Pure over `args` so the wiring stays hermetic: trims each raw and treats
/// `None`/empty/whitespace as absent. Numeric raws (`--font-size`,
/// `--opacity`) stay strings here; [`load_merged_config`] validates them
/// fail-closed (with usage) before the merge runs, and the merge validates
/// again, so direct API misuse fails closed too.
pub(crate) fn cli_overrides_from_args(args: &Args) -> bitty_config::file::CliOverrides {
    bitty_config::file::CliOverrides {
        theme: args
            .theme
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        font_family: args
            .font_family
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        font_size: args
            .font_size
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        opacity: args
            .opacity
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
    }
}

/// Names the CLI flag behind an appearance-override validation error for the
/// fail-closed message. `theme` is pre-validated by CTX-1339 (it used to fail
/// only at merge); any unexpected field falls back to the flag group.
pub(crate) fn appearance_flag_for_field(field: Option<&str>) -> &'static str {
    match field {
        Some("appearance.theme") => "--theme",
        Some("font.family") => "--font-family",
        Some("font.size") => "--font-size",
        Some("window.opacity") => "--opacity",
        _ => "--font-family/--font-size/--opacity",
    }
}

/// Shared probe + load + merge behind startup and `config check` (CTX-0169).
///
/// Resolution (per #271 and `lua-and-xdg.md` §Layers):
/// - User file: `--config` CLI wins over `BITTY_CONFIG` env, else the XDG
///   default probe (`init.lua`, then `config.lua` alias, then canonical
///   `init.lua`). Missing default-probe files yield defaults; missing
///   explicit (`--config`/`BITTY_CONFIG`) files fail closed.
/// - Profile: `--profile` CLI wins over `BITTY_PROFILE` env, loaded from
///   `$XDG_CONFIG_HOME/bitty/profiles/<name>.lua` as the `Profile` layer
///   UNDER the user file (`init.lua` still wins; `--theme` wins over both).
///   Requested-but-missing/invalid profiles fail closed (no fallback).
/// - Merge: `CLI (appearance flags) > user file > profile > defaults` via
///   `bitty-config::file::resolve_effective_full` (merge sorts by
///   `LayerKind::precedence`, never by load order).
/// - `--config` + `--profile` together: both layers load (explicit file wins
///   over the profile, same as `init.lua` over profile) with a stderr warning.
///
/// CTX-0180: CLI appearance overrides (`--font-family`/`--font-size`/
/// `--opacity`) extend the [`bitty_config::file::CliOverrides`] built here —
/// one `Cli` plan carrying every present CLI field — so this function's shape
/// stays stable. Theme/profile resolution is untouched.
///
/// Returns the merged layers plus the probed user path and the resolved
/// profile identity. impure (filesystem + env); total (all failures become
/// `Err(String)`).
pub(crate) fn load_merged_config(args: &Args) -> Result<LoadedConfig, String> {
    load_merged_config_typed(args).map_err(LoadFailure::into_message)
}

/// Typed form of [`load_merged_config`] used by `config check`, `doctor`, and
/// the reload engine.
///
/// The failure keeps the `E_CONFIG_MODULE_*` record when a module loader
/// refused, so each path reports the contract's typed outcome rather than
/// only the flattened message. The rendered message is unchanged, so every
/// existing caller sees the same text.
pub(crate) fn load_merged_config_typed(args: &Args) -> Result<LoadedConfig, LoadFailure> {
    resolve_merged_config(args)
}

/// Classified form of [`load_merged_config`] for the startup fallback.
fn resolve_merged_config(args: &Args) -> Result<LoadedConfig, LoadFailure> {
    resolve_merged_config_in(args, LoadMode::Strict)
}

/// Shared strict/startup loader (CTX-1490, issue #2580).
///
/// The strict mode is byte-identical to the pre-#2580 behavior: any invalid
/// part rejects the load. Startup mode drops only the invalid part of a
/// present external layer (table-level salvage), keeps every other valid
/// element/layer, and never aborts on external configuration; explicit
/// missing paths, profile selection errors, usage errors, and internal
/// defects stay fatal in both modes.
fn resolve_merged_config_in(args: &Args, mode: LoadMode) -> Result<LoadedConfig, LoadFailure> {
    let startup = mode == LoadMode::Startup;
    let mut diagnostics = StartupDiagnostics::default();
    let mut deny = SafeDeny::default();
    // CTX-0346 `--safe` (R-009/P0-AC-019, spec rule 5): select the built-in
    // safe effective config and do not read any external layer. User files,
    // `BITTY_CONFIG`, profiles, and CLI appearance overrides are ignored —
    // decoration geometry is forced to `0/0/1/0/0` and the outline pair to
    // the opaque `#FFFFFF`/`#808080` built-ins, consistent with the
    // `--safe` plugin-VM guarantee. This also means a hostile or invalid
    // user config can never abort safe startup or validation. Non-safe
    // behavior is unchanged.
    if args.safe {
        let merged = bitty_config::safe_merged().map_err(|err| {
            LoadFailure::fatal(format!("bitty: invalid built-in safe config: {err}"))
        })?;
        return Ok(LoadedConfig {
            merged,
            probed: None,
            profile_name: None,
            profile_path: None,
            file_loaded: false,
            diagnostics,
        });
    }
    // Env overrides (12-factor, test-friendly): BITTY_CONFIG (path),
    // BITTY_PROFILE (name). CLI flags win over env (pure resolvers).
    let bitty_config_env = std::env::var("BITTY_CONFIG").ok();
    let bitty_profile_env = std::env::var("BITTY_PROFILE").ok();
    let explicit = bitty_config::file::resolve_config_explicit(
        args.config_path.as_deref(),
        bitty_config_env.as_deref(),
    );
    let explicit_from_cli = args
        .config_path
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty());
    let probed = bitty_config::file::probe_config_path(explicit.as_deref());
    let mut file_layer: Option<bitty_config::LayeredPlan> = None;
    let mut used_path: Option<std::path::PathBuf> = None;
    let mut file_loaded = false;
    if let Some(probe) = probed.clone() {
        if probe.path.exists() {
            if startup {
                // CTX-1490: startup keeps every valid table and reports each
                // dropped one. A whole-file failure (syntax, runtime, budget,
                // undeclared keys) still drops only this layer.
                match bitty_config::file::load_user_layer_salvaging(&probe.path) {
                    Ok(salvaged) => {
                        diagnostics.extend_salvage(&salvaged.layer.source, &salvaged.diagnostics);
                        deny.record_salvage(&salvaged.diagnostics);
                        used_path = Some(probe.path.clone());
                        file_layer = Some(salvaged.layer);
                        file_loaded = true;
                    }
                    Err(err) => {
                        diagnostics.push_layer("config file", &probe.path, &err);
                        deny.deny_all_sensitive();
                    }
                }
            } else {
                match bitty_config::file::load_user_layer(&probe.path) {
                    Ok(layer) => {
                        used_path = Some(probe.path.clone());
                        file_layer = Some(layer);
                        file_loaded = true;
                    }
                    Err(err) => {
                        return Err(LoadFailure::config_error(
                            format!(
                                "bitty: invalid config file '{}': {err}",
                                probe.path.display()
                            ),
                            &err,
                            true,
                        ));
                    }
                }
            }
        } else if probe.explicit {
            if explicit_from_cli {
                return Err(LoadFailure::fatal(format!(
                    "bitty: --config '{}' not found",
                    probe.path.display()
                )));
            }
            return Err(LoadFailure::fatal(format!(
                "bitty: BITTY_CONFIG '{}' not found",
                probe.path.display()
            )));
        }
    }
    // Named profile (fail-closed): validate, resolve under the user-level
    // XDG root (XDG_CONFIG_DIRS never consulted), load as Profile layer.
    //
    // CTX-1404 selection order: `--profile` (C) > `BITTY_PROFILE` (E) >
    // persisted User selector (S). An explicit one-launch selection always
    // wins and never rewrites the selector; a persisted selector is used
    // only when neither C nor E is present. A broken selected chain fails
    // closed instead of falling back to the other source.
    let cli_profile_request = bitty_config::file::resolve_profile_request(
        args.profile.as_deref(),
        bitty_profile_env.as_deref(),
    );
    let selector_request = file_layer
        .as_ref()
        .and_then(|layer| layer.plan.selector.as_ref())
        .map(|selector| selector.profile.clone());
    let profile_from_selector = cli_profile_request.is_none() && selector_request.is_some();
    let profile_request = cli_profile_request.or(selector_request);
    let profile_from_cli = args
        .profile
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty());
    // A persisted selector resolves beside the user file that carries it:
    // the default root yields `<config>/bitty/profiles`, while an explicit
    // `--config /custom/init.lua` yields `/custom/profiles` (matching
    // `bitty init`, which writes profiles beside the explicit selector).
    // One-launch `--profile`/`BITTY_PROFILE` keep the user-root resolver.
    let selector_profile_dir = used_path
        .as_ref()
        .and_then(|path| path.parent())
        .map(|parent| parent.join(bitty_config::file::PROFILES_DIR_NAME));
    let mut profile_layers: Vec<bitty_config::LayeredPlan> = Vec::new();
    let mut profile_path: Option<std::path::PathBuf> = None;
    // Reported profile identity: cleared when startup drops the profile, so
    // the app reports the actual source instead of claiming a layer that did
    // not participate (CTX-1490 review finding 3).
    let mut profile_name = profile_request.clone();
    if let Some(requested) = profile_request.clone() {
        let resolved_path = if profile_from_selector {
            match &selector_profile_dir {
                Some(dir) => Ok(dir.join(format!("{requested}.lua"))),
                None => bitty_config::file::profile_file_path(&requested),
            }
        } else {
            bitty_config::file::profile_file_path(&requested)
        };
        let invalid_selection = |err: &bitty_config::ConfigError| -> LoadFailure {
            if profile_from_cli {
                LoadFailure::fatal(format!("bitty: invalid --profile '{requested}': {err}"))
            } else if profile_from_selector {
                LoadFailure::fatal(format!(
                    "bitty: invalid selected profile '{requested}': {err}"
                ))
            } else {
                LoadFailure::fatal(format!("bitty: invalid BITTY_PROFILE '{requested}': {err}"))
            }
        };
        let missing_selection = |path: &std::path::Path| -> LoadFailure {
            if profile_from_cli {
                LoadFailure::fatal(format!(
                    "bitty: --profile '{requested}' not found ('{}')",
                    path.display()
                ))
            } else if profile_from_selector {
                LoadFailure::fatal(format!(
                    "bitty: selected profile '{requested}' not found ('{}')",
                    path.display()
                ))
            } else {
                LoadFailure::fatal(format!(
                    "bitty: BITTY_PROFILE '{requested}' not found ('{}')",
                    path.display()
                ))
            }
        };
        let resolved = match resolved_path {
            Ok(path) => Some(path),
            Err(err) => {
                if startup && profile_from_selector {
                    // A persisted selector is external configuration too: a
                    // renamed/removed profile must not block startup. The
                    // selector is not rewritten; the next launch retries.
                    diagnostics.push(format!(
                        "bitty: warning: ignoring persisted profile selector '{requested}': {err}; ignored; using defaults and remaining layers"
                    ));
                    profile_name = None;
                    // A selector-only miss loads no profile layer, so nothing
                    // was resurrected from below; keep the other surfaces as
                    // the remaining layers declare them.
                    None
                } else {
                    return Err(invalid_selection(&err));
                }
            }
        };
        let resolved = match resolved {
            Some(path) if path.exists() => Some(path),
            Some(path) => {
                if startup && profile_from_selector {
                    diagnostics.push(format!(
                        "bitty: warning: ignoring persisted profile selector '{requested}': not found ('{}'); ignored; using defaults and remaining layers",
                        path.display()
                    ));
                    profile_name = None;
                    // Nothing was resurrected: the missing profile contributed
                    // no layer, so do not deny unrelated sensitive surfaces.
                    None
                } else {
                    return Err(missing_selection(&path));
                }
            }
            None => None,
        };
        if let Some(resolved) = resolved {
            // CTX-0759 (#1366): resolve the single-parent `extends` chain
            // (base-first `Profile` layers); the child overrides the base per
            // field. CTX-1490: startup salvages each profile link and, when
            // the chain itself is unusable (cycle, missing parent, invalid
            // name, syntax/undeclared keys), drops the profile layer with a
            // diagnostic instead of aborting. Strict diagnostic commands keep
            // the exact error.
            if startup {
                let chain = match (&selector_profile_dir, profile_from_selector) {
                    (Some(dir), true) => {
                        bitty_config::file::load_profile_chain_in_dir_salvaging(&requested, dir)
                    }
                    _ => bitty_config::file::load_profile_chain_salvaging(&requested),
                };
                match chain {
                    Ok(links) => {
                        profile_path = Some(resolved.clone());
                        for link in links {
                            diagnostics.extend_salvage(&link.layer.source, &link.diagnostics);
                            deny.record_salvage(&link.diagnostics);
                            profile_layers.push(link.layer);
                        }
                    }
                    Err(err) => {
                        diagnostics.push_layer("profile file", &resolved, &err);
                        deny.deny_all_sensitive();
                        profile_name = None;
                    }
                }
            } else {
                let chain = match (&selector_profile_dir, profile_from_selector) {
                    (Some(dir), true) => {
                        bitty_config::file::load_profile_chain_in_dir(&requested, dir)
                    }
                    _ => bitty_config::file::load_profile_chain(&requested),
                };
                match chain {
                    Ok(layers) => {
                        profile_path = Some(resolved.clone());
                        profile_layers = layers;
                    }
                    Err(err) => {
                        return Err(LoadFailure::config_error(
                            format!(
                                "bitty: invalid profile file '{}': {err}",
                                resolved.display()
                            ),
                            &err,
                            true,
                        ));
                    }
                }
            }
        }
        // `--config` + `--profile` together: both layers stay loaded; the
        // explicit file wins over the profile (init.lua semantics). Warn so
        // the composition is never silent.
        if !profile_from_selector
            && used_path.is_some()
            && probed.as_ref().is_some_and(|p| p.explicit)
        {
            let name = profile_request.as_deref().unwrap_or_default();
            eprintln!(
                "bitty: warning: --config with --profile '{name}': profile layers under the explicit file (explicit file wins)"
            );
        }
    }
    // CTX-0180: one Cli layer for every present appearance flag (`--theme`
    // plus `--font-family`/`--font-size`/`--opacity`). Invalid appearance
    // raws (including an unknown `--theme`, CTX-1339) fail closed here with
    // usage (exit 2 at the caller), so later merge errors are attributable
    // to the merged layers rather than to CLI input.
    let cli = cli_overrides_from_args(args);
    if let Err(err) = cli.validate_appearance_overrides() {
        let flag = appearance_flag_for_field(err.field());
        return Err(LoadFailure::fatal(format!(
            "bitty: invalid {flag}: {err}\n{}",
            help_text()
        )));
    }
    // CTX-1339: a user file is only blameable for a merge failure when the
    // merge succeeds without it. Re-merging without the user layer (profiles
    // and CLI only) distinguishes a broken file from a profile/CLI error that
    // merely surfaced while a valid file was present. The retry only runs on
    // the failure path and only when a user file actually participated.
    //
    // CTX-1490: on startup a merge failure is a last-resort layer-level
    // salvage. Drop the lower-precedence profile chain first (keeping the user
    // file), then the user file (keeping the profiles), and only then fall
    // back to built-ins through a recoverable failure. Strict callers keep the
    // exact classified error.
    let mut merged = match bitty_config::file::resolve_effective_with_profiles(
        file_layer.clone(),
        profile_layers.clone(),
        &cli,
    ) {
        Ok(merged) => merged,
        Err(err) if startup => {
            if !profile_layers.is_empty() {
                if let Ok(recovered) = bitty_config::file::resolve_effective_with_profiles(
                    file_layer.clone(),
                    Vec::new(),
                    &cli,
                ) {
                    diagnostics.push(format!(
                        "bitty: warning: ignoring profile layers{}: {err}; ignored; using defaults and remaining layers",
                        profile_path
                            .as_ref()
                            .map(|path| format!(" ('{}')", path.display()))
                            .unwrap_or_default()
                    ));
                    profile_path = None;
                    profile_name = None;
                    deny.deny_all_sensitive();
                    recovered
                } else if file_layer.is_some() {
                    let recovered = bitty_config::file::resolve_effective_with_profiles(
                        None,
                        profile_layers.clone(),
                        &cli,
                    )
                    .map_err(|_| {
                        LoadFailure::config_error(
                            format!("bitty: invalid configuration: {err}; ignored; using defaults"),
                            &err,
                            true,
                        )
                    })?;
                    diagnostics.push(format!(
                        "bitty: warning: ignoring invalid config file '{}': {err}; ignored; using defaults and remaining layers",
                        used_path
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| String::from("(unknown)"))
                    ));
                    file_loaded = false;
                    deny.deny_all_sensitive();
                    recovered
                } else {
                    deny.deny_all_sensitive();
                    return Err(LoadFailure::config_error(
                        format!("bitty: invalid configuration: {err}; ignored; using defaults"),
                        &err,
                        true,
                    ));
                }
            } else if file_layer.is_some() {
                let recovered =
                    bitty_config::file::resolve_effective_with_profiles(None, Vec::new(), &cli)
                        .map_err(|_| {
                            LoadFailure::config_error(
                                format!(
                                    "bitty: invalid configuration: {err}; ignored; using defaults"
                                ),
                                &err,
                                true,
                            )
                        })?;
                diagnostics.push(format!(
                    "bitty: warning: ignoring invalid config file '{}': {err}; ignored; using defaults and remaining layers",
                    used_path
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| String::from("(unknown)"))
                ));
                file_loaded = false;
                deny.deny_all_sensitive();
                recovered
            } else {
                deny.deny_all_sensitive();
                return Err(LoadFailure::recoverable(format!(
                    "bitty: invalid configuration: {err}; ignored; using defaults"
                )));
            }
        }
        Err(err) => {
            let retry_profiles = used_path.as_ref().map(|_| profile_layers);
            let user_file_causal = retry_profiles.is_some_and(|profiles| {
                bitty_config::file::resolve_effective_with_profiles(None, profiles, &cli).is_ok()
            });
            return Err(classify_merge_failure(
                &err,
                used_path.as_deref(),
                profile_path.as_deref(),
                user_file_causal,
            ));
        }
    };
    // CTX-1784: the help overlay left Core for the `bitty-terminal.help`
    // plugin, so `toggle_help` / `show_help` are retired action spellings. A
    // config that kept the old default must keep every OTHER binding: drop the
    // retired binding alone (it never dispatches and never shadows a shipped
    // default) and report it. Runs on the strict (`config check`, `doctor`,
    // reload) and startup paths alike, so the drop is attributed to the
    // migration instead of looking like a config mistake.
    for message in bitty_config::keymap::strip_retired_bindings(&mut merged.effective.keymaps) {
        diagnostics.push(format!(
            "bitty: warning: ignoring retired keymap binding: {message}"
        ));
    }
    // CTX-1490 review finding 1: a salvaged/dropped security-sensitive element
    // must never resurrect a more-permissive lower-layer value. Apply the
    // deny overlay after the normal merge and before validation/installation.
    if startup {
        deny.apply(&mut merged.effective);
        if let Some(summary) = deny.summary() {
            diagnostics.set_summary(summary);
        }
        merged.effective.validate().map_err(|err| {
            LoadFailure::fatal(format!("bitty: invalid built-in deny overlay: {err}"))
        })?;
    }
    // CTX-2464 (OQ-047): a `local:<name>` selection is resolved here, on the
    // one load path shared by startup, `config check`, doctor, and reload.
    // The built-in path performs no filesystem access. A missing, malformed,
    // unreadable, or readability-failing file is a recoverable first-start
    // failure like any other unusable external user layer; a reload keeps
    // the last good effective config (the engine never adopts the error).
    // CTX-1490: startup drops only the unusable theme selection (the rest of
    // the effective config stays) instead of discarding every layer.
    if let Err(error) = bitty_config::local_theme::apply_selection(&mut merged.effective) {
        if startup && merged.effective.appearance.theme.take().is_some() {
            diagnostics.push(format!(
                "bitty: warning: ignoring 'appearance.theme': {error}; ignored; using defaults and remaining layers"
            ));
        } else {
            return Err(LoadFailure::recoverable(format!("bitty: {error}")));
        }
    }
    Ok(LoadedConfig {
        merged,
        probed,
        profile_name,
        profile_path,
        file_loaded,
        diagnostics,
    })
}

/// Loads the effective config for `args` on the strict path.
///
/// - User file: `--config` wins over `BITTY_CONFIG`, else `init.lua`, else
///   the `config.lua` alias, else the canonical `init.lua` path.
/// - Profile: `--profile` wins over `BITTY_PROFILE`, loaded from
///   `profiles/<name>.lua` UNDER the user file (`init.lua` still wins).
/// - A missing **probed** file yields defaults (no error); a missing
///   **explicit** `--config`/`BITTY_CONFIG` file, or a requested-but-missing
///   profile, fails closed.
/// - A present-but-invalid file (Lua syntax/runtime/budget/shape/validation)
///   fails closed with a user-facing message (caller prints to stderr and
///   exits non-zero; no panic, no silent ignore).
/// - Merges `CLI (appearance flags) > file > profile > defaults` via `bitty-config`
///   and resolves `appearance.theme` through the preset registry.
///
/// This is the diagnostic/reload path (`config check`, `doctor`, live reload).
/// The app-start path uses [`load_startup_config`], which salvages invalid
/// top-level elements instead.
///
/// impure (filesystem reads + env vars XDG/HOME/BITTY_*); total (all failures
/// become `Err(String)`).
#[cfg(test)]
pub(crate) fn load_app_config(args: &Args) -> Result<AppConfig, String> {
    load_app_config_typed(args).map_err(LoadFailure::into_message)
}

/// Typed form of the strict `config check`/`doctor` resolver, used by the reload engine.
///
/// A module refusal keeps its `E_CONFIG_MODULE_*` record, so the reload result
/// can carry the typed outcome while the running plan stays untouched.
pub(crate) fn load_app_config_typed(args: &Args) -> Result<AppConfig, LoadFailure> {
    resolve_app_config_in(args, LoadMode::Strict).map(|(app, _)| app)
}

/// Strict classified form used by the classifier unit tests.
#[cfg(test)]
fn resolve_app_config(args: &Args) -> Result<AppConfig, LoadFailure> {
    resolve_app_config_in(args, LoadMode::Strict).map(|(app, _)| app)
}

/// Classified form of the strict `config check`/`doctor` resolver with an explicit load mode.
fn resolve_app_config_in(
    args: &Args,
    mode: LoadMode,
) -> Result<(AppConfig, StartupDiagnostics), LoadFailure> {
    let loaded = resolve_merged_config_in(args, mode)?;
    let merged = loaded.merged;
    let probed = loaded.probed;
    let profile_request = loaded.profile_name;
    let profile_path = loaded.profile_path;
    let file_loaded = loaded.file_loaded;
    let diagnostics = loaded.diagnostics;
    let mut file_path: Option<std::path::PathBuf> = None;
    if let Some(probe) = &probed {
        if probe.path.exists() {
            if probe.fallback_name {
                eprintln!(
                    "bitty: using fallback '{}' (canonical is 'init.lua')",
                    probe.path.display()
                );
            }
            // CTX-1490: startup salvage may have dropped the whole file; do
            // not claim it loaded when its layer no longer participates.
            if file_loaded {
                file_path = Some(probe.path.clone());
            }
        }
    }
    // Attribute the theme source for title/demo/log evidence. The merge
    // attribution answers which layer won `appearance.theme`; fall back to
    // CLI-vs-file presence when the field is at defaults.
    let source: &'static str = match merged.source_of("appearance.theme").map(|s| s.layer) {
        Some(bitty_config::LayerKind::Cli) => "cli",
        Some(bitty_config::LayerKind::User) => "file",
        Some(bitty_config::LayerKind::Profile) => "profile",
        _ => "default",
    };
    let effective = merged.effective;
    // CTX-0951: dual `light:<name>,dark:<name>` resolves to the active half
    // via the startup OS query (dark-first while the query degrades to
    // Unknown). Single names keep the existing status path; unknown halves
    // stay FallbackUnknown observers (validation already failed closed).
    let prefer_light = startup_prefer_light();
    // CTX-2464: a local selection was already folded into
    // `appearance.colors` by `resolve_merged_config`. It has no static
    // registry entry, so the title identity is the normalized
    // `local:<name>` reference and the base preset is the designed default;
    // the custom palette supplies every rendered color role.
    let local_reference = effective
        .appearance
        .theme
        .as_deref()
        .and_then(|raw| bitty_config::theme::parse_theme_selection(raw).ok())
        .and_then(|selection| match selection {
            bitty_config::theme::ThemeSelection::Single(name)
                if bitty_config::theme::is_local_theme_reference(&name) =>
            {
                Some(name)
            }
            _ => None,
        });
    let (resolution, theme_name) = if let Some(local) = local_reference {
        (bitty_config::theme::ThemeResolution::Named, local)
    } else {
        let (theme, resolution) = bitty_config::theme::resolve_selection_with_status(
            effective.appearance.theme.as_deref(),
            prefer_light,
        );
        (resolution, theme.name.to_string())
    };
    // Log unknown-theme fallbacks (the pure resolver stays silent for tests).
    if resolution == bitty_config::theme::ThemeResolution::FallbackUnknown {
        let raw = effective.appearance.theme.as_deref().unwrap_or_default();
        eprintln!(
            "bitty: unknown theme '{raw}'; falling back to '{}'",
            bitty_config::theme::DEFAULT_THEME_NAME
        );
    }
    if let Some(p) = &file_path {
        eprintln!(
            "bitty: config loaded from '{}' (theme={:?} resolution={resolution:?} source={source})",
            p.display(),
            effective.appearance.theme.as_deref().unwrap_or("(default)")
        );
    } else if args.theme.as_deref().is_some_and(|t| !t.trim().is_empty()) {
        eprintln!(
            "bitty: CLI theme {:?} (resolution={resolution:?} source={source})",
            args.theme.as_deref().unwrap_or_default()
        );
    }
    if let (Some(name), Some(path)) = (&profile_request, &profile_path) {
        eprintln!(
            "bitty: profile '{name}' from '{}' (source={source})",
            path.display()
        );
    }
    Ok((
        AppConfig {
            effective,
            file_path,
            profile_name: profile_request,
            profile_path,
            theme_name,
            resolution,
            source,
        },
        diagnostics,
    ))
}

/// Result of the process-startup config resolution (CTX-1339, issue #2225).
pub(crate) struct StartupConfig {
    /// The config startup continues with.
    pub(crate) app: AppConfig,
    /// User-facing diagnostics to print before startup proceeds; `None` when
    /// the external configuration loaded normally.
    pub(crate) diagnostics: Option<String>,
}

/// Whether this process has no last-good config plan (R-009 first start).
///
/// The predicate is existing state, not a launch counter: the reload context
/// owns the last-good plan and is installed only after a successful startup
/// load (`config_reload::install`). At startup `current_effective()` is
/// `None`, so there is no plan to retain and the first-start fallback applies.
/// Once the context exists, every later failure keeps `engine.current()`
/// (`reload_into` reports `load-error` without replacing the plan), so the
/// fallback never runs there.
fn is_first_start() -> bool {
    crate::config_reload::current_effective().is_none()
}

/// Resolve the startup config, degrading to [`bitty_config::LayerKind::CoreDefaults`]
/// on first start.
///
/// Pure over the classified load result and the predicate so both branches are
/// deterministically testable. `first_start` is [`is_first_start`] in
/// production; a later failure (an installed last-good plan) stays fail-closed
/// and returns the original message unchanged.
///
/// Startup mode has already salvaged invalid top-level elements and dropped
/// unusable external layers before this point, so the `Ok` path carries the
/// surviving layers plus their diagnostics. Only a present-but-unusable
/// external layer that could not be salvaged is recoverable; explicitly
/// missing `--config`/`BITTY_CONFIG` paths, profile selection failures, CLI
/// usage errors, and an invalid built-in plan keep their fail-closed exit.
///
/// The fallback is the unmodified built-in plan: no file, profile, CLI, or
/// safe-mode decoration participates, so startup never exits on unusable
/// external configuration and never claims values the user did not provide.
///
/// # Errors
///
/// Returns the original load message when no first-start fallback applies, or
/// a diagnostic if the built-in plan itself is invalid (defense in depth).
fn resolve_startup_config(
    loaded: Result<(AppConfig, StartupDiagnostics), LoadFailure>,
    first_start: bool,
) -> Result<StartupConfig, String> {
    match loaded {
        Ok((app, diagnostics)) => Ok(StartupConfig {
            app,
            diagnostics: diagnostics.render(),
        }),
        Err(failure) if first_start && failure.fallback_allowed => Ok(StartupConfig {
            app: builtin_app_config()?,
            diagnostics: Some(format!(
                "{}\nbitty: first start with unusable configuration; continuing with the built-in defaults (fix the configuration and restart; 'bitty config check' reports details)",
                failure.message
            )),
        }),
        Err(failure) => Err(failure.message),
    }
}

/// Loads the config for the process-startup path, applying the R-009
/// first-start fallback.
///
/// Startup-only: the reload resolver keeps calling the strict resolver
/// (`load_app_config_typed`), so a later broken reload retains its last-good plan instead of
/// replacing it with built-ins.
///
/// # Errors
///
/// Same as [`resolve_startup_config`].
pub(crate) fn load_startup_config(args: &Args) -> Result<StartupConfig, String> {
    resolve_startup_config(
        resolve_app_config_in(args, LoadMode::Startup),
        is_first_start(),
    )
}

/// Builds the unmodified `CoreDefaults` plan used by the first-start fallback.
fn builtin_app_config() -> Result<AppConfig, String> {
    // An empty layer stack merges to built-in defaults with `CoreDefaults`
    // attribution and runs the same validation as the normal merge.
    let merged = bitty_config::merge_layers(Vec::new())
        .map_err(|err| format!("bitty: invalid built-in config: {err}"))?;
    let effective = merged.effective;
    let (theme, resolution) = bitty_config::theme::resolve_selection_with_status(
        effective.appearance.theme.as_deref(),
        startup_prefer_light(),
    );
    Ok(AppConfig {
        effective,
        file_path: None,
        profile_name: None,
        profile_path: None,
        theme_name: theme.name.to_string(),
        resolution,
        source: "default",
    })
}

/// Short usage for `bitty config` (stderr, fail-closed exit 2).
pub(crate) fn config_usage() -> String {
    "usage: bitty config <path|check|show|validate|migrate|edit|profile>\n\
     \x20      [--format table|json|jsonl] [--config PATH] [--profile NAME]\n\
     \n\
     verbs:\n\
     \x20 path      print the resolved config file path\n\
     \x20 check     load + validate; print per-key sources (cli/file/profile/default)\n\
     \x20 show      load + validate; same rows, JSON carries layer attribution\n\
     \x20 validate  load + validate only; exit 2 when invalid, no key dump\n\
     \x20 migrate   apply config_version transforms and rewrite the file\n\
     \x20           [--dry-run] [--backup|--no-backup] (--backup is the default;\n\
     \x20           --safe refuses: safe mode never writes)\n\
     \x20 edit      open the file in $VISUAL/$EDITOR (vi fallback), then validate\n\
     \x20           (--safe is rejected: safe mode never reads the edited file)\n\
     \x20 profile   manage named profiles\n\
     \x20           (create|clone|rename|delete|list|show|use|get|set|edit|path)\n\
     \n\
     config file: $XDG_CONFIG_HOME/bitty/init.lua (fallback config.lua alias)\n\
     profiles: $XDG_CONFIG_HOME/bitty/profiles/<name>.lua\n\
     \x20         (--profile, else BITTY_PROFILE, else the persisted init.lua selector)\n\
     env: BITTY_CONFIG (path), BITTY_PROFILE (name); CLI flags win over env\n\
     aliases: bitty +show-config / +validate-config / +edit-config (same code)"
        .to_string()
}

/// Default editor when neither `$VISUAL` nor `$EDITOR` is set.
const fn default_editor(windows: bool) -> &'static str {
    if windows { "notepad.exe" } else { "vi" }
}

/// Resolves the editor for `config edit` with the target platform injected so
/// both Windows and POSIX fallbacks are testable on every host.
pub(crate) fn resolve_editor_with_env_for(
    visual: Option<&str>,
    editor: Option<&str>,
    windows: bool,
) -> String {
    for cmd in [visual, editor].into_iter().flatten() {
        let trimmed = cmd.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    default_editor(windows).to_string()
}

/// Resolves the editor for `config edit` without touching the process:
/// `$VISUAL`, then `$EDITOR`, then the platform default (`notepad.exe` on
/// Windows, `vi` elsewhere). Pure over injected values for headless tests.
pub(crate) fn resolve_editor_with_env(visual: Option<&str>, editor: Option<&str>) -> String {
    resolve_editor_with_env_for(visual, editor, cfg!(windows))
}

/// Live-environment editor resolution.
fn resolve_editor() -> String {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    resolve_editor_with_env(visual.as_deref(), editor.as_deref())
}

/// Expands one `~`-anchored background-image path against `$HOME`
/// (CTX-0347, RFC-0001/OQ-042).
///
/// `bitty-config` validates the accepted syntax (`absolute | ~`); the app is
/// the environment boundary, so it resolves the home anchor once at config
/// mapping and the runtime/loader only ever see absolute paths. A `~` path
/// with `$HOME` unset fails closed; absolute paths pass through unchanged.
pub(crate) fn expand_home_path(raw: &str) -> Result<String, String> {
    expand_home_path_with(
        raw,
        std::env::var_os("HOME")
            .as_deref()
            .map(std::path::Path::new),
    )
}

/// [`expand_home_path`] with the home directory injected, so tests are
/// hermetic across platforms (Windows CI has no `$HOME`).
pub(crate) fn expand_home_path_with(
    raw: &str,
    home: Option<&std::path::Path>,
) -> Result<String, String> {
    if raw != "~" && !raw.starts_with("~/") {
        return Ok(raw.to_string());
    }
    let home =
        home.ok_or_else(|| format!("bitty: '{raw}' is '~'-anchored but $HOME is not set"))?;
    let joined = if raw == "~" {
        home.to_path_buf()
    } else {
        home.join(&raw[2..])
    };
    Ok(joined.to_string_lossy().into_owned())
}

/// Starter `init.lua` written by `config edit` only when the file is missing.
/// Never used to overwrite existing content.
///
/// The body is assembled from the same documented sections as the generated
/// profile, so the two templates cannot disagree on nested shape, comments,
/// defaults, or indentation.
pub(crate) fn starter_init_lua() -> String {
    let mut out = String::new();
    out.push_str("-- bitty user configuration (Lua, wezterm-style).\n");
    out.push_str("-- Evaluated in the bitty-lua sandbox (same budgets as plugins; no io/os).\n");
    out.push_str("-- Unknown keys fail closed; validate with `bitty config check`.\n");
    out.push_str("-- Chrome keys are keymap-driven (single-owner rule): a bound chord is\n");
    out.push_str("-- consumed by its action and never reaches the shell; unbound keys (Tab,\n");
    out.push_str("-- arrows, plain letters) always go to the shell. The shipped map uses Alt\n");
    out.push_str("-- as Mod; set mod_key = \"super\" at top level to rebind it.\n");
    out.push_str("-- Commented lines and blocks are schema examples: uncomment what you need;\n");
    out.push_str("-- every uncommented value is a shipped default.\n");
    out.push_str("return {\n");
    out.push_str(&crate::init::init_render_appearance_section(
        bitty_config::theme::DARK_THEME_ALIAS,
    ));
    out.push_str(&crate::init::init_documented_font_defaults());
    out.push_str(&crate::init::init_documented_window());
    out.push_str(&crate::init::init_documented_layout());
    out.push_str(&crate::init::init_documented_decoration_defaults());
    out.push_str(&crate::init::init_documented_terminal_defaults());
    out.push_str(&crate::init::init_documented_selection());
    out.push_str(&crate::init::init_documented_mouse());
    out.push_str(&crate::init::init_documented_workspace());
    out.push_str(&crate::init::init_documented_scrollbar());
    out.push_str(&crate::init::init_documented_views());
    out.push_str(&crate::init::init_documented_input());
    out.push_str(&crate::init::init_documented_close_confirm());
    out.push_str(&crate::init::init_documented_keymaps());
    out.push_str("}\n");
    out
}

/// Formats one `config check` row: `dotted.key = value (source)`.
fn check_row(key: &str, value: String, source: &str) -> String {
    format!("{key} = {value} ({source})")
}

/// Source label for a merged layer: `cli`, `file: <path>`,
/// `profile: <path>`, `default`, or the raw layer label for future layers.
pub(crate) fn layer_source_label(
    merged: &bitty_config::MergedConfig,
    field: &str,
    file_path: Option<&std::path::Path>,
    profile_path: Option<&std::path::Path>,
) -> String {
    match merged.source_of(field).map(|s| s.layer) {
        Some(bitty_config::LayerKind::Cli) => "cli".to_string(),
        Some(bitty_config::LayerKind::User) => match file_path {
            Some(p) => format!("file: {}", p.display()),
            None => "file".to_string(),
        },
        Some(bitty_config::LayerKind::Profile) => match profile_path {
            Some(p) => format!("profile: {}", p.display()),
            None => "profile".to_string(),
        },
        Some(layer) => {
            if layer == bitty_config::LayerKind::CoreDefaults {
                "default".to_string()
            } else {
                layer.label().to_string()
            }
        }
        None => "default".to_string(),
    }
}

/// CTX-0979: Core draws no workspace display. `workspace.show_bar` and
/// `workspace.bar.edge` stay accepted in `bitty-config` for the bar plugin
/// to read; Core no longer maps them onto a runtime band.
/// Runs `bitty config <verb>`; returns the process exit code.
///
/// - `path`: print resolved path (0) or fail closed (2) when no root exists.
/// - `check`: load + validate via the startup path, print per-key sources
///   (0); invalid files reuse the startup error verbatim (2).
/// - `edit`: mkdir parents + starter-when-missing, open `$VISUAL`/`$EDITOR`
///   (0 on editor success; 1 on spawn failure; editor non-zero propagates).
pub(crate) fn run_config_subcommand(cmd: ConfigCommand, args: &Args) -> i32 {
    if cmd == ConfigCommand::Profile {
        return crate::profile::run_profile_subcommand(args);
    }
    if !args.config_args.is_empty() {
        eprintln!(
            "bitty config {}: unexpected argument '{}'\n{}",
            cmd.name(),
            args.config_args[0],
            config_usage()
        );
        return 2;
    }
    // BITTY_CONFIG env participates exactly like --config (CLI wins).
    let bitty_config_env = std::env::var("BITTY_CONFIG").ok();
    let explicit = bitty_config::file::resolve_config_explicit(
        args.config_path.as_deref(),
        bitty_config_env.as_deref(),
    );
    let format = match config_format(args) {
        Ok(format) => format,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    // bitty#2923: `--dry-run` / `--backup` belong to `config migrate`.
    // Parsing is guarded by the verb, so reaching here with them set on
    // another verb is a usage error, not a silently ignored flag.
    if cmd != ConfigCommand::Migrate && (args.config_dry_run || args.config_backup.is_some()) {
        eprintln!(
            "bitty config {}: --dry-run/--backup are only valid for `config migrate`\n{}",
            cmd.name(),
            config_usage()
        );
        return 2;
    }

    // `config edit --safe` would edit a file that safe mode then ignores:
    // validation would silently check the built-in config instead of the
    // edited bytes. Reject it rather than report a false success.
    if cmd == ConfigCommand::Edit && args.safe {
        let message = "bitty config edit: --safe is not supported (safe mode never reads the edited file; run without --safe)";
        if format == ConfigFormat::Json {
            println!(
                "{}",
                config_error_envelope(
                    &config_command_spelling(args, ConfigCommand::Edit),
                    args,
                    "E_SAFE_UNSUPPORTED",
                    message,
                    false
                )
            );
        }
        eprintln!("{message}");
        return 2;
    }
    // `show`/`check` keep the exact text path below; JSON goes through the
    // bounded typed projection (same loader, same attribution).
    if matches!(cmd, ConfigCommand::Check | ConfigCommand::Show) && format != ConfigFormat::Table {
        return run_config_show_json(args, cmd, format);
    }
    match cmd {
        ConfigCommand::Path => match bitty_config::file::probe_config_path(explicit.as_deref()) {
            Some(probed) => {
                println!("{}", probed.path.display());
                0
            }
            None => {
                eprintln!("bitty config path: no config root ($XDG_CONFIG_HOME or $HOME unset)");
                2
            }
        },
        ConfigCommand::Check | ConfigCommand::Show => match load_merged_config_typed(args) {
            Ok(loaded) => {
                // CTX-1784: strict loads never salvage a table, but migration
                // diagnostics (a retired `keymaps[].action` dropped during
                // resolve) are still reported here, so `config check` explains
                // the binding it ignored instead of failing on it.
                if let Some(rendered) = loaded.diagnostics.render() {
                    eprintln!("{rendered}");
                }
                let merged = loaded.merged;
                let probed = loaded.probed;
                let profile_request = loaded.profile_name;
                let profile_path = loaded.profile_path;
                let file_path = probed
                    .as_ref()
                    .filter(|p| p.path.exists())
                    .map(|p| p.path.clone());
                // MSRV 1.85: no let-chains; nest instead of `if let ... && ...`.
                if let Some(probe) = &probed {
                    if probe.fallback_name && probe.path.exists() {
                        eprintln!(
                            "bitty: using fallback '{}' (canonical is 'init.lua')",
                            probe.path.display()
                        );
                    }
                }
                // bitty#2923: report the file's declared shape version and,
                // when older, the one-line migration hint. An unversioned
                // file is version 0 (the pre-version shape) and still loads.
                if let Some(path) = file_path.as_deref() {
                    if let Ok(version) = bitty_config::file::load_config_version(path) {
                        let value = version.unwrap_or(0);
                        let rendered = if value < bitty_config::CURRENT_CONFIG_VERSION {
                            format!("{value} (migration available: bitty config migrate)")
                        } else {
                            value.to_string()
                        };
                        let source = if version.is_some() { "file" } else { "default" };
                        println!("{}", check_row("config_version", rendered, source));
                    }
                }
                // Profile identity first so per-key `profile: <path>`
                // sources have context even when the profile loses every key.
                if let (Some(name), Some(path)) = (&profile_request, &profile_path) {
                    println!(
                        "{}",
                        check_row(
                            "profile",
                            format!("\"{name}\""),
                            &format!("profile: {}", path.display()),
                        )
                    );
                } else {
                    println!(
                        "{}",
                        check_row("profile", String::from("(none)"), "default")
                    );
                }
                let e = &merged.effective;
                let src = |field: &str| {
                    layer_source_label(
                        &merged,
                        field,
                        file_path.as_deref(),
                        profile_path.as_deref(),
                    )
                };
                let theme = e
                    .appearance
                    .theme
                    .as_deref()
                    .map_or(String::from("(default)"), |t| format!("\"{t}\""));
                println!(
                    "{}",
                    check_row("appearance.theme", theme, &src("appearance.theme"))
                );
                println!(
                    "{}",
                    check_row(
                        "font.family",
                        format!("\"{}\"", e.font.family),
                        &src("font.family")
                    )
                );
                println!(
                    "{}",
                    check_row("font.size", format!("{}", e.font.size), &src("font.size"))
                );
                println!(
                    "{}",
                    check_row(
                        "window.opacity",
                        format!("{}", e.window.opacity),
                        &src("window.opacity")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "window.padding",
                        format!("{}", e.window.padding),
                        &src("window.padding")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "window.radius_px",
                        format!("{}", e.window.radius_px),
                        &src("window.radius_px")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "window.background_image",
                        e.window
                            .background_image
                            .as_deref()
                            .map_or(String::from("(unset)"), |v| format!("\"{v}\"")),
                        &src("window.background_image")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "window.background_fit",
                        e.window
                            .background_fit
                            .map(|f| f.as_str().to_string())
                            .unwrap_or_else(|| String::from("(default fill)")),
                        &src("window.background_fit")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "window.background_opacity",
                        e.window
                            .background_opacity
                            .map_or(String::from("(default 1.0)"), |v| format!("{v}")),
                        &src("window.background_opacity")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "window.background_position",
                        e.window
                            .background_position
                            .map(|p| p.as_str().to_string())
                            .unwrap_or_else(|| String::from("(default center)")),
                        &src("window.background_position")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "terminal.scrollback",
                        format!("{}", e.terminal.scrollback),
                        &src("terminal.scrollback")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "terminal.shell",
                        e.terminal
                            .shell
                            .as_deref()
                            .map_or(String::from("(unset)"), |v| format!("\"{v}\"")),
                        &src("terminal.shell")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "terminal.scroll_lines_per_notch",
                        format!("{}", e.terminal.scroll_lines_per_notch),
                        &src("terminal.scroll_lines_per_notch")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "terminal.scroll_pixels_per_notch",
                        format!("{}", e.terminal.scroll_pixels_per_notch),
                        &src("terminal.scroll_pixels_per_notch")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "terminal.page_scroll_percent",
                        format!("{}", e.terminal.page_scroll_percent),
                        &src("terminal.page_scroll_percent")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "terminal.cursor_style",
                        e.terminal.cursor_style.as_str().to_string(),
                        &src("terminal.cursor_style")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "terminal.bell",
                        e.terminal.bell.as_str().to_string(),
                        &src("terminal.bell")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "terminal.ambiguous_width",
                        e.terminal.ambiguous_width.as_str().to_string(),
                        &src("terminal.ambiguous_width")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "terminal.bidi",
                        e.terminal.bidi.as_str().to_string(),
                        &src("terminal.bidi")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "selection.auto_copy",
                        format!("{}", e.selection.auto_copy),
                        &src("selection.auto_copy")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "history.capture.transcript",
                        format!("{}", e.history.capture.transcript),
                        &src("history.capture.transcript")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "history.capture.commands",
                        format!("{}", e.history.capture.commands),
                        &src("history.capture.commands")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "layout.gaps_in",
                        format!("{}", e.layout.gaps_in),
                        &src("layout.gaps_in")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "layout.gaps_out",
                        format!("{}", e.layout.gaps_out),
                        &src("layout.gaps_out")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "layout.resize_step",
                        // `{}` (shortest round-trip Display), not `{:.3}`:
                        // the check output must report the effective value
                        // (e.g. 0.0104), not a rounded one (CodeRabbit PR #1708).
                        format!("{}", e.layout.resize_step),
                        &src("layout.resize_step")
                    )
                );
                for (field, value) in [
                    ("decoration.gaps_in", e.decoration.gaps_in),
                    ("decoration.gaps_out", e.decoration.gaps_out),
                    ("decoration.border", e.decoration.border),
                    ("decoration.radius", e.decoration.radius),
                    ("decoration.content_inset", e.decoration.content_inset),
                ] {
                    println!("{}", check_row(field, format!("{value}"), &src(field)));
                }
                // CTX-0344: report the resolved outline-width triple. The
                // base inherits `decoration.border`; the focused/idle rows are
                // the resolved values with their source.
                let resolved_widths = e.decoration.resolve_outline_width();
                let base_width = e.decoration.border_width.unwrap_or(e.decoration.border);
                println!(
                    "{}",
                    check_row(
                        "decoration.border_width",
                        e.decoration
                            .border_width
                            .map_or_else(|| format!("{base_width} (inherited)"), |v| v.to_string()),
                        &src("decoration.border_width"),
                    )
                );
                let width_pair_source = |explicit: bool| -> String {
                    if explicit {
                        String::new()
                    } else if e.decoration.border_width.is_some() {
                        String::from("inherited decoration.border_width")
                    } else {
                        String::from("inherited decoration.border")
                    }
                };
                for (field, value, explicit) in [
                    (
                        "decoration.border_width_focused",
                        resolved_widths.focused,
                        e.decoration.border_width_focused.is_some(),
                    ),
                    (
                        "decoration.border_width_idle",
                        resolved_widths.idle,
                        e.decoration.border_width_idle.is_some(),
                    ),
                ] {
                    let source = width_pair_source(explicit);
                    let source = if source.is_empty() {
                        src(field)
                    } else {
                        format!("resolved: {source}")
                    };
                    println!("{}", check_row(field, value.to_string(), &source));
                }
                // CTX-0340: report the resolved focused/idle outline pair
                // (theme token / base / explicit pair) with its source, plus
                // the advisory AC-3 idle-contrast note when it is below the
                // 1.5:1 floor. AC-3 never changes the exit code.
                // CTX-0951: dual themes show the startup-active half
                // (dark-first while the OS query degrades to Unknown).
                let theme = e.effective_theme_for(startup_prefer_light());
                let outline = e.decoration.resolve_outline(&theme);
                println!(
                    "{}",
                    check_row(
                        "decoration.border_color",
                        e.decoration
                            .border_color
                            .map_or_else(|| String::from("(unset)"), |c| c.to_hex()),
                        &src("decoration.border_color"),
                    )
                );
                // The focused/idle rows are the *resolved* values; their
                // source is the explicit key when set, else the base, else the
                // theme token.
                let pair_source = |explicit: bool| -> String {
                    if explicit {
                        String::new()
                    } else if e.decoration.border_color.is_some() {
                        String::from("inherited decoration.border_color")
                    } else {
                        String::from("theme token")
                    }
                };
                let focused_explicit = e.decoration.border_color_focused.is_some();
                let idle_explicit = e.decoration.border_color_idle.is_some();
                for (field, value, explicit) in [
                    (
                        "decoration.border_color_focused",
                        outline.focused.to_hex(),
                        focused_explicit,
                    ),
                    (
                        "decoration.border_color_idle",
                        outline.idle.to_hex(),
                        idle_explicit,
                    ),
                ] {
                    let source = pair_source(explicit);
                    let source = if source.is_empty() {
                        src(field)
                    } else {
                        format!("resolved: {source}")
                    };
                    println!("{}", check_row(field, value, &source));
                }
                if let Some(warning) = e.decoration.idle_contrast_warning(&theme) {
                    println!(
                        "{}",
                        check_row("decoration.border_color_idle.advisory", warning, "advisory")
                    );
                }
                // CTX-1418 (#2370): report the built-in preset readability
                // policy. The summary keeps one stable row; violations and
                // documented exemptions are printed individually so a
                // regression names the exact role and measurement. The same
                // rows back the `bitty-config` catalog test, so `config check`
                // and CI can never disagree about what "readable" means.
                let contrast = bitty_config::theme::contrast_checks(&theme);
                let ratio_of = |role: bitty_config::theme::ContrastRole| {
                    contrast
                        .iter()
                        .find(|row| row.role == role)
                        .map_or(0.0, |row| row.ratio)
                };
                let violations: Vec<_> = contrast.iter().filter(|row| !row.passed).collect();
                println!(
                    "{}",
                    check_row(
                        "theme.contrast",
                        format!(
                            "fg {:.2}:1, min ANSI {:.2}:1, cursor {:.2}:1, selection {:.2}:1/{:.2}:1, ring {:.2}:1",
                            ratio_of(bitty_config::theme::ContrastRole::Foreground),
                            bitty_config::theme::min_ansi_text_contrast(&theme),
                            ratio_of(bitty_config::theme::ContrastRole::Cursor),
                            ratio_of(bitty_config::theme::ContrastRole::SelectionText),
                            ratio_of(bitty_config::theme::ContrastRole::SelectionSurface),
                            ratio_of(bitty_config::theme::ContrastRole::HelpRing),
                        ),
                        "policy",
                    )
                );
                for row in contrast
                    .iter()
                    .filter(|row| row.advisory && row.ratio < row.floor)
                {
                    println!(
                        "{}",
                        check_row(
                            &format!("theme.contrast.advisory.{}", row.role.label()),
                            format!(
                                "{:.2}:1 below the {:.1}:1 advisory (surface token, never gated)",
                                row.ratio, row.floor
                            ),
                            "advisory",
                        )
                    );
                }
                for row in contrast.iter().filter(|row| row.exemption.is_some()) {
                    println!(
                        "{}",
                        check_row(
                            &format!("theme.contrast.exempt.{}", row.role.label()),
                            format!(
                                "{:.2}:1 (floor {:.1}:1) - {}",
                                row.ratio,
                                row.floor,
                                row.exemption.unwrap_or_default()
                            ),
                            "documented",
                        )
                    );
                }
                for row in &violations {
                    println!(
                        "{}",
                        check_row(
                            &format!("theme.contrast.violation.{}", row.role.label()),
                            format!("{:.2}:1 (floor {:.1}:1)", row.ratio, row.floor),
                            "policy",
                        )
                    );
                }
                let hue_violations = bitty_config::theme::hue_violations(&theme);
                if let Some(reason) = bitty_config::theme::hue_collision_exemption(&theme) {
                    println!(
                        "{}",
                        check_row("theme.hue.exempt", reason.to_string(), "documented")
                    );
                }
                for row in &hue_violations {
                    println!(
                        "{}",
                        check_row(
                            &format!("theme.hue.violation.ansi{}-ansi{}", row.first, row.second),
                            format!(
                                "dE {:.1} (floor {:.1}), hue {:.0}deg (floor {:.0}deg)",
                                row.delta_e,
                                bitty_config::theme::MIN_ANSI_FAMILY_DELTA_E,
                                row.hue_delta,
                                bitty_config::theme::MIN_ANSI_FAMILY_HUE_DEGREES,
                            ),
                            "policy",
                        )
                    );
                }
                println!(
                    "{}",
                    check_row(
                        "theme.contrast.result",
                        if violations.is_empty() && hue_violations.is_empty() {
                            String::from("pass")
                        } else {
                            format!(
                                "{} contrast violation(s), {} hue collision(s)",
                                violations.len(),
                                hue_violations.len()
                            )
                        },
                        "policy",
                    )
                );
                // CTX-0343 (RFC-0001/OQ-041): report the merged per-View
                // override set, one row per selector-qualified field, with
                // per-field source attribution. The set is presentation-only
                // and live-reconciled; per-View AC-1/AC-2 runs at first match.
                for entry in &e.views {
                    for (leaf, value) in [
                        (
                            "border_color",
                            entry
                                .overrides
                                .border_color
                                .map(|c| c.to_hex())
                                .unwrap_or_else(|| String::from("(unset)")),
                        ),
                        (
                            "border_color_focused",
                            entry
                                .overrides
                                .border_color_focused
                                .map(|c| c.to_hex())
                                .unwrap_or_else(|| String::from("(unset)")),
                        ),
                        (
                            "border_color_idle",
                            entry
                                .overrides
                                .border_color_idle
                                .map(|c| c.to_hex())
                                .unwrap_or_else(|| String::from("(unset)")),
                        ),
                        (
                            "border_width",
                            entry
                                .overrides
                                .border_width
                                .map_or_else(|| String::from("(unset)"), |v| v.to_string()),
                        ),
                        (
                            "border_width_focused",
                            entry
                                .overrides
                                .border_width_focused
                                .map_or_else(|| String::from("(unset)"), |v| v.to_string()),
                        ),
                        (
                            "border_width_idle",
                            entry
                                .overrides
                                .border_width_idle
                                .map_or_else(|| String::from("(unset)"), |v| v.to_string()),
                        ),
                        (
                            "background_image",
                            entry
                                .overrides
                                .background_image
                                .clone()
                                .unwrap_or_else(|| String::from("(unset)")),
                        ),
                        (
                            "background_fit",
                            entry
                                .overrides
                                .background_fit
                                .map(|f| f.as_str().to_string())
                                .unwrap_or_else(|| String::from("(unset)")),
                        ),
                    ] {
                        let field = entry.field_path(leaf);
                        println!("{}", check_row(&field, value, &src(&field)));
                    }
                }
                // CTX-0341 (RFC-0002): report the resolved animation contract
                // (durations/easings are already `spring`-resolved and
                // bounded; the reload diff is live).
                for (field, value) in [
                    (
                        "appearance.animations.enabled",
                        e.animations.enabled.to_string(),
                    ),
                    (
                        "appearance.animations.reduced_motion",
                        e.animations.reduced_motion.as_str().to_string(),
                    ),
                    (
                        "appearance.animations.duration_ms.open",
                        e.animations.duration_ms.open.to_string(),
                    ),
                    (
                        "appearance.animations.duration_ms.close",
                        e.animations.duration_ms.close.to_string(),
                    ),
                    (
                        "appearance.animations.duration_ms.focus",
                        e.animations.duration_ms.focus.to_string(),
                    ),
                    (
                        "appearance.animations.duration_ms.workspace",
                        e.animations.duration_ms.workspace.to_string(),
                    ),
                    (
                        "appearance.animations.duration_ms.move",
                        e.animations.duration_ms.r#move.to_string(),
                    ),
                    (
                        "appearance.animations.duration_ms.resize",
                        e.animations.duration_ms.resize.to_string(),
                    ),
                    (
                        "appearance.animations.duration_ms.drag",
                        e.animations.duration_ms.drag.to_string(),
                    ),
                    (
                        "appearance.animations.easing.open",
                        e.animations.easing.open.as_str().to_string(),
                    ),
                    (
                        "appearance.animations.easing.close",
                        e.animations.easing.close.as_str().to_string(),
                    ),
                    (
                        "appearance.animations.easing.focus",
                        e.animations.easing.focus.as_str().to_string(),
                    ),
                    (
                        "appearance.animations.easing.workspace",
                        e.animations.easing.workspace.as_str().to_string(),
                    ),
                    (
                        "appearance.animations.easing.move",
                        e.animations.easing.r#move.as_str().to_string(),
                    ),
                    (
                        "appearance.animations.easing.resize",
                        e.animations.easing.resize.as_str().to_string(),
                    ),
                    (
                        "appearance.animations.easing.drag",
                        e.animations.easing.drag.as_str().to_string(),
                    ),
                ] {
                    println!("{}", check_row(field, value, &src(field)));
                }
                println!(
                    "{}",
                    check_row(
                        "scrollbar.mode",
                        e.scrollbar.mode.as_str().to_string(),
                        &src("scrollbar.mode")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "scrollbar.width",
                        format!("{}", e.scrollbar.width),
                        &src("scrollbar.width")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "mouse.focus_follows_mouse",
                        format!("{}", e.mouse.focus_follows_mouse),
                        &src("mouse.focus_follows_mouse")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "mouse.focus_follows_mouse_delay_ms",
                        format!("{}", e.mouse.focus_follows_mouse_delay_ms),
                        &src("mouse.focus_follows_mouse_delay_ms")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "mouse.right",
                        format!("\"{}\"", e.mouse.right.canonical()),
                        &src("mouse.right")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "mouse.middle",
                        format!("\"{}\"", e.mouse.middle.canonical()),
                        &src("mouse.middle")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "mod_key",
                        format!("\"{}\"", e.mod_key.canonical()),
                        &src("mod_key")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "close_confirm",
                        format!("\"{}\"", e.close_confirm.as_str()),
                        &src("close_confirm")
                    )
                );
                println!(
                    "{}",
                    check_row(
                        "keymaps",
                        format!("{} entries", e.keymaps.len()),
                        &src("keymaps")
                    )
                );
                // CLI-printable keymap introspection (DEC-0007): one row per
                // resolved binding, `user` entries from the config file and
                // the rest from the shipped defaults (CTX-0153).
                match bitty_config::keymap::resolve_keymaps(e) {
                    Ok(maps) => {
                        for m in &maps {
                            let origin = if m.from_default {
                                String::from("default")
                            } else {
                                match &file_path {
                                    Some(p) => format!("file: {}", p.display()),
                                    None => String::from("file"),
                                }
                            };
                            println!(
                                "{}",
                                check_row(
                                    &format!("keymaps[{}]", m.id()),
                                    format!(
                                        "\"{}\" -> {} ({})",
                                        m.chord.canonical(),
                                        m.action.canonical(),
                                        m.context
                                    ),
                                    &origin
                                )
                            );
                        }
                    }
                    Err(err) => {
                        eprintln!("bitty config check: invalid keymaps: {err}");
                        return 2;
                    }
                }
                // CTX-0347 (RFC-0001/OQ-042): the background-image pipeline is
                // a validation step, not a paint step. `config check` runs the
                // exact startup gate — approved-root policy, canonicalize,
                // regular file, BG-1..BG-3, format/animation sniff, decode,
                // BG-4/BG-5 admission — so a missing file, an unapproved
                // root, an animated container, or an over-limit image fails
                // here with a source-attributed key before anything paints.
                // CTX-0951: same startup-appearance rule as a fresh launch.
                match runtime_config_from_effective_for(e, startup_prefer_light()) {
                    Ok(cfg) => {
                        if let Err(err) = bitty_runtime::validate_background_images(&cfg) {
                            eprintln!("bitty config check: {err}");
                            return 2;
                        }
                    }
                    Err(err) => {
                        eprintln!("{err}");
                        return 2;
                    }
                }
                0
            }
            Err(failure) => {
                // A module refusal keeps its typed record in `message`
                // (`code=`, `phase=`, `module_spec=`, `source=`), so the text
                // path reports the contract outcome without a second line.
                if let Some(diagnostic) = failure.module_diagnostic() {
                    debug_assert!(failure.message.contains(diagnostic.code().as_str()));
                }
                eprintln!("{}", failure.message);
                2
            }
        },
        // Handled before the positional rejection above; kept exhaustive.
        ConfigCommand::Profile => crate::profile::run_profile_subcommand(args),
        ConfigCommand::Migrate => run_config_migrate(args, format),
        ConfigCommand::Validate => run_config_validate(args, format),
        ConfigCommand::Edit => run_config_edit(args, format),
    }
}

// ---------------------------------------------------------------------------
// `bitty config show|validate|edit` machine surface (CTX-1467, issue #2464)
// ---------------------------------------------------------------------------

/// Maximum bytes for a `config --format` value (matches `list`).
const MAX_CONFIG_FORMAT_LEN: usize = 16;
/// Bound on the JSON key projection (30 rows today; defense in depth).
const MAX_CONFIG_ROWS: usize = 64;
/// Bound on a diagnostic string embedded in an envelope.
const MAX_CONFIG_MESSAGE_BYTES: usize = 1024;

/// Output shape for `bitty config show|validate|edit` (and the profile
/// subcommands, CTX-1589).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigFormat {
    /// Human rows / plain diagnostics (not a machine contract).
    Table,
    /// One compact versioned envelope (`jsonl` is the same single line).
    Json,
}

/// Parses `--format` for config actions (fail-closed, exit 2 upstream).
pub(crate) fn config_format(args: &Args) -> Result<ConfigFormat, String> {
    match args.config_format.as_deref() {
        None => Ok(ConfigFormat::Table),
        Some(value) => {
            if value.len() > MAX_CONFIG_FORMAT_LEN || value.contains('\0') {
                return Err(format!(
                    "bitty config: unknown --format {value:?} (want table|json|jsonl)\n{}",
                    config_usage()
                ));
            }
            match value.trim().to_ascii_lowercase().as_str() {
                "table" => Ok(ConfigFormat::Table),
                "json" | "jsonl" => Ok(ConfigFormat::Json),
                other => Err(format!(
                    "bitty config: unknown --format {other:?} (want table|json|jsonl)\n{}",
                    config_usage()
                )),
            }
        }
    }
}

/// Envelope `command` value: the invoked alias or the canonical verb.
fn config_command_spelling(args: &Args, cmd: ConfigCommand) -> String {
    match args.plus_action {
        Some(action) => action.name().to_string(),
        None => format!("config {}", cmd.name()),
    }
}

/// Char-boundary truncation for diagnostics.
pub(crate) fn bounded_message(raw: &str) -> String {
    if raw.len() <= MAX_CONFIG_MESSAGE_BYTES {
        return raw.to_string();
    }
    let mut out = String::with_capacity(MAX_CONFIG_MESSAGE_BYTES);
    for ch in raw.chars() {
        if out.len() + ch.len_utf8() > MAX_CONFIG_MESSAGE_BYTES {
            break;
        }
        out.push(ch);
    }
    out.push_str("...");
    out
}

/// One typed value in the bounded key projection.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ConfigValue {
    /// String value.
    Text(String),
    /// Numeric value rendered with `Display` (stable, locale-independent).
    Number(String),
    /// Boolean value.
    Bool(bool),
    /// Absent optional value.
    Null,
    /// String list.
    List(Vec<String>),
}

impl ConfigValue {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Text(_) => "string",
            Self::Number(_) => "number",
            Self::Bool(_) => "boolean",
            Self::Null => "null",
            Self::List(_) => "string[]",
        }
    }

    pub(crate) fn json(&self) -> String {
        match self {
            Self::Text(value) => format!("\"{}\"", crate::list::json_escape(value)),
            Self::Number(value) => value.clone(),
            Self::Bool(value) => value.to_string(),
            Self::Null => String::from("null"),
            Self::List(values) => format!(
                "[{}]",
                values
                    .iter()
                    .map(|value| format!("\"{}\"", crate::list::json_escape(value)))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        }
    }
}

/// One projected effective-config row with attribution.
struct ConfigRow {
    key: &'static str,
    value: ConfigValue,
    layer: String,
    source: String,
}

/// Source layer label for one field (`core-defaults` when unattributed).
fn config_layer(merged: &bitty_config::MergedConfig, field: &str) -> String {
    merged.source_of(field).map_or_else(
        || String::from("core-defaults"),
        |source| source.layer.label().to_string(),
    )
}

/// Builds the bounded typed projection from a loaded config.
///
/// Values come straight from the same `MergedConfig` the text path prints;
/// attribution uses the shared [`layer_source_label`]. The projection is a
/// deliberately bounded core-key set (30 rows), not a second validator.
/// Returns the rows plus whether the bound truncated an over-large set.
fn config_rows(loaded: &LoadedConfig) -> (Vec<ConfigRow>, bool) {
    let merged = &loaded.merged;
    let effective = &merged.effective;
    let file_path = loaded
        .probed
        .as_ref()
        .filter(|probe| probe.path.exists())
        .map(|probe| probe.path.clone());
    let profile_path = loaded.profile_path.clone();
    let source = |field: &str| {
        layer_source_label(merged, field, file_path.as_deref(), profile_path.as_deref())
    };
    let mut rows: Vec<ConfigRow> = Vec::with_capacity(32);
    // `profile` is loader state, not a merged config field: attribute it from
    // `LoadedConfig` so a selected profile is never reported as a default.
    let (profile_layer, profile_source) = match (&loaded.profile_name, &loaded.profile_path) {
        (Some(_), Some(path)) => (
            String::from("profile"),
            format!("profile: {}", path.display()),
        ),
        (Some(_), None) => (String::from("profile"), String::from("profile")),
        _ => (String::from("core-defaults"), String::from("default")),
    };
    rows.push(ConfigRow {
        key: "profile",
        value: loaded
            .profile_name
            .as_deref()
            .map_or(ConfigValue::Null, |name| {
                ConfigValue::Text(name.to_string())
            }),
        layer: profile_layer,
        source: profile_source,
    });
    let mut push = |field: &'static str, value: ConfigValue| {
        rows.push(ConfigRow {
            key: field,
            value,
            layer: config_layer(merged, field),
            source: source(field),
        });
    };

    push(
        "appearance.theme",
        effective
            .appearance
            .theme
            .as_deref()
            .map_or(ConfigValue::Null, |theme| {
                ConfigValue::Text(theme.to_string())
            }),
    );
    push(
        "appearance.colors",
        ConfigValue::Bool(effective.appearance.colors.is_some()),
    );
    push(
        "font.family",
        ConfigValue::Text(effective.font.family.clone()),
    );
    push(
        "font.size",
        ConfigValue::Number(format!("{}", effective.font.size)),
    );
    push(
        "font.fallback",
        ConfigValue::List(effective.font.fallback.clone()),
    );
    push(
        "window.opacity",
        ConfigValue::Number(format!("{}", effective.window.opacity)),
    );
    push(
        "window.padding",
        ConfigValue::Number(format!("{}", effective.window.padding)),
    );
    push(
        "window.radius_px",
        ConfigValue::Number(format!("{}", effective.window.radius_px)),
    );
    push(
        "terminal.scrollback",
        ConfigValue::Number(format!("{}", effective.terminal.scrollback)),
    );
    push(
        "terminal.shell",
        effective
            .terminal
            .shell
            .as_deref()
            .map_or(ConfigValue::Null, |shell| {
                ConfigValue::Text(shell.to_string())
            }),
    );
    push(
        "terminal.cursor_style",
        ConfigValue::Text(effective.terminal.cursor_style.as_str().to_string()),
    );
    push(
        "terminal.bell",
        ConfigValue::Text(effective.terminal.bell.as_str().to_string()),
    );
    push(
        "terminal.ambiguous_width",
        ConfigValue::Text(effective.terminal.ambiguous_width.as_str().to_string()),
    );
    push(
        "terminal.bidi",
        ConfigValue::Text(effective.terminal.bidi.as_str().to_string()),
    );
    push(
        "terminal.page_scroll_percent",
        ConfigValue::Number(format!("{}", effective.terminal.page_scroll_percent)),
    );
    push(
        "selection.auto_copy",
        ConfigValue::Bool(effective.selection.auto_copy),
    );
    push(
        "layout.gaps_in",
        ConfigValue::Number(format!("{}", effective.layout.gaps_in)),
    );
    push(
        "layout.gaps_out",
        ConfigValue::Number(format!("{}", effective.layout.gaps_out)),
    );
    push(
        "layout.resize_step",
        ConfigValue::Number(format!("{}", effective.layout.resize_step)),
    );
    push(
        "decoration.border",
        ConfigValue::Number(format!("{}", effective.decoration.border)),
    );
    push(
        "decoration.radius",
        ConfigValue::Number(format!("{}", effective.decoration.radius)),
    );
    push(
        "decoration.content_inset",
        ConfigValue::Number(format!("{}", effective.decoration.content_inset)),
    );
    push(
        "scrollbar.mode",
        ConfigValue::Text(effective.scrollbar.mode.as_str().to_string()),
    );
    push(
        "scrollbar.width",
        ConfigValue::Number(format!("{}", effective.scrollbar.width)),
    );
    push(
        "mouse.focus_follows_mouse",
        ConfigValue::Bool(effective.mouse.focus_follows_mouse),
    );
    push(
        "mouse.right",
        ConfigValue::Text(effective.mouse.right.canonical().to_string()),
    );
    push(
        "mouse.middle",
        ConfigValue::Text(effective.mouse.middle.canonical().to_string()),
    );
    push(
        "mod_key",
        ConfigValue::Text(effective.mod_key.canonical().to_string()),
    );
    push(
        "close_confirm",
        ConfigValue::Text(effective.close_confirm.as_str().to_string()),
    );
    push(
        "keymaps",
        ConfigValue::Number(format!("{}", effective.keymaps.len())),
    );
    let theme = effective.effective_theme_for(startup_prefer_light());
    let violations = bitty_config::theme::contrast_violations(&theme).len();
    // Derived readability policy, not an attributed config key.
    rows.push(ConfigRow {
        key: "theme.contrast",
        value: ConfigValue::Text(if violations == 0 {
            String::from("pass")
        } else {
            format!("{violations} violation(s)")
        }),
        layer: String::from("policy"),
        source: String::from("policy"),
    });
    let truncated = rows.len() > MAX_CONFIG_ROWS;
    rows.truncate(MAX_CONFIG_ROWS);
    (rows, truncated)
}

/// Renders one path/profile pair for an envelope.
fn config_path_json(path: Option<&std::path::Path>) -> String {
    path.map_or_else(
        || String::from("null"),
        |path| {
            format!(
                "\"{}\"",
                crate::list::json_escape(&path.display().to_string())
            )
        },
    )
}

/// Renders the `config show` success envelope.
fn config_show_envelope(command: &str, loaded: &LoadedConfig) -> String {
    let (rows, truncated) = config_rows(loaded);
    let file_path = loaded
        .probed
        .as_ref()
        .filter(|probe| probe.path.exists())
        .map(|probe| probe.path.as_path());
    let mut out = String::with_capacity(2048);
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "{{\"v\":1,\"command\":\"{}\",\"ok\":true,\"result\":{{\"kind\":\"config\",\"valid\":true,\"path\":{},\"profile\":{},\"config_version\":{},\"count\":{},\"truncated\":{},\"keys\":[",
            crate::list::json_escape(command),
            config_path_json(file_path),
            loaded.profile_name.as_deref().map_or_else(
                || String::from("null"),
                |name| format!("\"{}\"", crate::list::json_escape(name))
            ),
            config_version_json(loaded),
            rows.len(),
            truncated
        ),
    );
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "{{\"key\":\"{}\",\"value\":{},\"type\":\"{}\",\"layer\":\"{}\",\"source\":\"{}\"}}",
                row.key,
                row.value.json(),
                row.value.kind(),
                crate::list::json_escape(&row.layer),
                crate::list::json_escape(&row.source)
            ),
        );
    }
    out.push_str("]}}");
    out
}

/// Renders a failed config envelope (`ok:false` + typed error).
fn config_error_envelope(
    command: &str,
    args: &Args,
    code: &str,
    message: &str,
    valid: bool,
) -> String {
    let explicit = bitty_config::file::resolve_config_explicit(
        args.config_path.as_deref(),
        std::env::var("BITTY_CONFIG").ok().as_deref(),
    );
    let path = bitty_config::file::probe_config_path(explicit.as_deref())
        .filter(|probe| probe.path.exists())
        .map(|probe| probe.path);
    let message = bounded_message(message);
    format!(
        "{{\"v\":1,\"command\":\"{}\",\"ok\":false,\"error\":{{\"class\":\"config\",\"code\":\"{}\",\"message\":\"{}\"}},\"result\":{{\"kind\":\"config\",\"valid\":{},\"path\":{},\"profile\":null,\"diagnostics\":[{{\"severity\":\"error\",\"message\":\"{}\"}}]}}}}",
        crate::list::json_escape(command),
        crate::list::json_escape(code),
        crate::list::json_escape(&message),
        valid,
        config_path_json(path.as_deref()),
        crate::list::json_escape(&message)
    )
}

/// `bitty config show --format json|jsonl` / `+show-config`.
fn run_config_show_json(args: &Args, cmd: ConfigCommand, format: ConfigFormat) -> i32 {
    debug_assert_eq!(format, ConfigFormat::Json);
    let command = config_command_spelling(args, cmd);
    match load_merged_config_typed(args) {
        Ok(loaded) => {
            println!("{}", config_show_envelope(&command, &loaded));
            0
        }
        Err(failure) => {
            let code = failure
                .module_diagnostic()
                .map_or("E_CONFIG_INVALID", |diagnostic| diagnostic.code().as_str());
            println!(
                "{}",
                config_error_envelope(&command, args, code, &failure.message, false)
            );
            eprintln!("{}", failure.message);
            2
        }
    }
}

/// `bitty config validate` / `+validate-config`.
///
/// Text mode prints one `config_version` line on success (bitty#2923) and the
/// loader error on stderr when invalid. JSON mode always emits the stable
/// envelope with the declared version.
fn run_config_validate(args: &Args, format: ConfigFormat) -> i32 {
    let command = config_command_spelling(args, ConfigCommand::Validate);
    match load_merged_config_typed(args) {
        Ok(loaded) => {
            let file_path = loaded
                .probed
                .as_ref()
                .filter(|probe| probe.path.exists())
                .map(|probe| probe.path.as_path());
            if format == ConfigFormat::Json {
                println!(
                    "{{\"v\":1,\"command\":\"{}\",\"ok\":true,\"result\":{{\"kind\":\"config\",\"valid\":true,\"path\":{},\"profile\":{},\"config_version\":{},\"diagnostics\":[]}}}}",
                    crate::list::json_escape(&command),
                    config_path_json(file_path),
                    loaded.profile_name.as_deref().map_or_else(
                        || String::from("null"),
                        |name| format!("\"{}\"", crate::list::json_escape(name))
                    ),
                    config_version_json(&loaded)
                );
            } else if let Some(path) = file_path {
                if let Ok(version) = bitty_config::file::load_config_version(path) {
                    println!("{}", config_version_line(version));
                }
            }
            0
        }
        Err(failure) => {
            if format == ConfigFormat::Json {
                let code = failure
                    .module_diagnostic()
                    .map_or("E_CONFIG_INVALID", |diagnostic| diagnostic.code().as_str());
                println!(
                    "{}",
                    config_error_envelope(&command, args, code, &failure.message, false)
                );
            }
            eprintln!("{}", failure.message);
            2
        }
    }
}

/// Bounded collision search for a migration backup sibling.
const MIGRATE_MAX_BACKUP_ATTEMPTS: u32 = 100;

/// Bounded collision search for an exclusive temporary sibling.
const MIGRATE_MAX_TEMP_ATTEMPTS: u32 = 16;

/// Process-local suffix source for atomic temporary siblings.
static MIGRATE_TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Renders the file's declared `config_version` for a JSON envelope.
///
/// `null` means no file participated; `0` means the file omitted the key
/// (the pre-version shape).
fn config_version_json(loaded: &LoadedConfig) -> String {
    let Some(path) = loaded
        .probed
        .as_ref()
        .filter(|probe| probe.path.exists())
        .map(|probe| probe.path.as_path())
    else {
        return String::from("null");
    };
    match bitty_config::file::load_config_version(path) {
        Ok(version) => version.unwrap_or(0).to_string(),
        Err(_) => String::from("null"),
    }
}

/// One-line text report of a file's declared version (bitty#2923).
fn config_version_line(version: Option<u32>) -> String {
    let value = version.unwrap_or(0);
    if value < bitty_config::CURRENT_CONFIG_VERSION {
        format!("config_version {value} (migration available: bitty config migrate)")
    } else {
        format!("config_version {value} (current)")
    }
}

/// Resolves the file `config migrate` rewrites.
///
/// `--profile NAME` selects `profiles/<name>.lua`; otherwise `--config` /
/// `BITTY_CONFIG` / the default probe select the user file. The two selectors
/// are mutually exclusive so a typo never migrates the wrong file.
fn resolve_migrate_target(args: &Args) -> Result<std::path::PathBuf, String> {
    let profile = args
        .profile
        .as_deref()
        .filter(|name| !name.trim().is_empty());
    if let Some(name) = profile {
        if args
            .config_path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
        {
            return Err(String::from(
                "bitty config migrate: choose either --config PATH or --profile NAME",
            ));
        }
        return bitty_config::file::profile_file_path(name)
            .map_err(|err| format!("bitty config migrate: invalid --profile '{name}': {err}"));
    }
    let env = std::env::var("BITTY_CONFIG").ok();
    let explicit =
        bitty_config::file::resolve_config_explicit(args.config_path.as_deref(), env.as_deref());
    let probed = bitty_config::file::probe_config_path(explicit.as_deref()).ok_or_else(|| {
        String::from("bitty config migrate: no config root ($XDG_CONFIG_HOME or $HOME unset)")
    })?;
    Ok(probed.path)
}

/// Size-bounded read of the file about to be migrated.
fn read_migrate_source(path: &std::path::Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|err| {
        format!(
            "bitty config migrate: no readable config file at '{}': {err}",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "bitty config migrate: refusing to migrate symlink '{}'",
            path.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "bitty config migrate: '{}' is not a regular file",
            path.display()
        ));
    }
    if meta.len() > bitty_config::file::MAX_CONFIG_FILE_BYTES as u64 {
        return Err(format!(
            "bitty config migrate: '{}' exceeds {} bytes",
            path.display(),
            bitty_config::file::MAX_CONFIG_FILE_BYTES
        ));
    }
    std::fs::read_to_string(path).map_err(|err| {
        format!(
            "bitty config migrate: cannot read '{}': {err}",
            path.display()
        )
    })
}

/// Prints a typed migration failure (JSON envelope on stdout when requested).
fn migrate_fail(
    command: &str,
    path: Option<&std::path::Path>,
    format: ConfigFormat,
    code: &str,
    message: &str,
    exit: i32,
) -> i32 {
    if format == ConfigFormat::Json {
        println!(
            "{}",
            config_migrate_error_envelope(command, path, code, message)
        );
    }
    eprintln!("{message}");
    exit
}

/// Renders a failed `config migrate` envelope.
fn config_migrate_error_envelope(
    command: &str,
    path: Option<&std::path::Path>,
    code: &str,
    message: &str,
) -> String {
    let message = bounded_message(message);
    format!(
        "{{\"v\":1,\"command\":\"{}\",\"ok\":false,\"error\":{{\"class\":\"config\",\"code\":\"{}\",\"message\":\"{}\"}},\"result\":{{\"kind\":\"config-migration\",\"path\":{},\"changes\":[],\"diagnostics\":[{{\"severity\":\"error\",\"message\":\"{}\"}}]}}}}",
        crate::list::json_escape(command),
        crate::list::json_escape(code),
        crate::list::json_escape(&message),
        config_path_json(path),
        crate::list::json_escape(&message)
    )
}

/// Fields of one successful `config migrate` report.
struct MigrateReport<'a> {
    /// Invoked command spelling (`config migrate`).
    command: &'a str,
    /// File that was inspected or rewritten.
    path: &'a std::path::Path,
    /// Declared source version.
    from: u32,
    /// Target version.
    to: u32,
    /// True when the file was not written.
    dry_run: bool,
    /// Backup path when one was written.
    backup: Option<&'a std::path::Path>,
    /// Per-key change list.
    changes: &'a [bitty_config::ConfigChange],
    /// True when the file was actually rewritten.
    migrated: bool,
}

/// Renders a successful `config migrate` envelope.
fn config_migrate_envelope(report: &MigrateReport<'_>) -> String {
    let MigrateReport {
        command,
        path,
        from,
        to,
        dry_run,
        backup,
        changes,
        migrated,
    } = report;
    let mut out = String::with_capacity(1024);
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "{{\"v\":1,\"command\":\"{}\",\"ok\":true,\"result\":{{\"kind\":\"config-migration\",\"path\":{},\"from\":{from},\"to\":{to},\"dry_run\":{dry_run},\"migrated\":{migrated},\"backup\":{},\"changes\":[",
            crate::list::json_escape(command),
            config_path_json(Some(path)),
            config_path_json(*backup)
        ),
    );
    for (index, change) in changes.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let from = change.from.as_deref().map_or_else(
            || String::from("null"),
            |value| format!("\"{}\"", crate::list::json_escape(value)),
        );
        let to = change.to.as_deref().map_or_else(
            || String::from("null"),
            |value| format!("\"{}\"", crate::list::json_escape(value)),
        );
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "{{\"key\":\"{}\",\"from\":{from},\"to\":{to}}}",
                crate::list::json_escape(&change.key)
            ),
        );
    }
    out.push_str("]}}");
    out
}

/// `bitty config migrate [--dry-run] [--backup|--no-backup]`.
///
/// Loads the selected file, computes the versioned change list, prints it,
/// and rewrites the file atomically only when not `--dry-run`. A file already
/// at [`bitty_config::CURRENT_CONFIG_VERSION`] is a no-op that never touches
/// the filesystem. Safe mode refuses because it never writes.
fn run_config_migrate(args: &Args, format: ConfigFormat) -> i32 {
    let command = config_command_spelling(args, ConfigCommand::Migrate);
    let dry_run = args.config_dry_run;
    let want_backup = args.config_backup.unwrap_or(true);
    if args.safe {
        return migrate_fail(
            &command,
            None,
            format,
            "E_SAFE_UNSUPPORTED",
            "bitty config migrate: --safe is not supported (safe mode never writes; run without --safe)",
            2,
        );
    }
    let target = match resolve_migrate_target(args) {
        Ok(path) => path,
        Err(message) => return migrate_fail(&command, None, format, "E_CONFIG_PATH", &message, 2),
    };
    let content = match read_migrate_source(&target) {
        Ok(content) => content,
        Err(message) => {
            return migrate_fail(
                &command,
                Some(&target),
                format,
                "E_CONFIG_PATH",
                &message,
                2,
            );
        }
    };
    let profile_selected = args
        .profile
        .as_deref()
        .is_some_and(|name| !name.trim().is_empty());
    let kind = if profile_selected {
        bitty_config::LayerKind::Profile
    } else {
        bitty_config::LayerKind::User
    };
    let source = bitty_config::ConfigSource::new(kind, Some(target.display().to_string()));
    let plan = match bitty_config::file::parse_lua_config(&content, &source) {
        Ok(plan) => plan,
        Err(err) => {
            let code = match err {
                bitty_config::ConfigError::ConfigVersionUnsupported { .. } => "E_CONFIG_VERSION",
                _ => "E_CONFIG_INVALID",
            };
            return migrate_fail(&command, Some(&target), format, code, &err.to_string(), 2);
        }
    };
    let from = plan.effective_schema_version();
    let current = bitty_config::CURRENT_CONFIG_VERSION;
    if from == current {
        if format == ConfigFormat::Json {
            println!(
                "{}",
                config_migrate_envelope(&MigrateReport {
                    command: &command,
                    path: &target,
                    from,
                    to: current,
                    dry_run,
                    backup: None,
                    changes: &[],
                    migrated: false,
                })
            );
        } else {
            println!(
                "bitty config migrate: '{}' is at config_version {from} (nothing to migrate)",
                target.display()
            );
        }
        return 0;
    }
    if from > current {
        let message = format!(
            "config_version {from} is not supported (max {current}); this build cannot read a newer config shape"
        );
        return migrate_fail(
            &command,
            Some(&target),
            format,
            "E_CONFIG_VERSION",
            &message,
            2,
        );
    }
    // Run the transform table even though version 1 only stamps the version:
    // it keeps the CLI on the same pipeline as the loader and makes a future
    // gap fail closed here too.
    if let Err(err) = bitty_config::migrate(plan.clone()) {
        return migrate_fail(
            &command,
            Some(&target),
            format,
            "E_CONFIG_MIGRATION",
            &err.to_string(),
            2,
        );
    }
    let changes = bitty_config::config_changes(&plan);
    // Version 1 has no key renames, so stamping the source is a complete
    // transform. A future transform that renames keys must add a Lua
    // serializer before this command can persist it; refuse rather than
    // write a version stamp that hides the unapplied change.
    if changes.iter().any(|change| change.key != "config_version") {
        return migrate_fail(
            &command,
            Some(&target),
            format,
            "E_CONFIG_MIGRATION",
            "bitty config migrate: this build cannot serialize field transforms; migrate manually",
            2,
        );
    }
    let rewritten = match bitty_config::stamp_config_version(&content, current) {
        Ok(rewritten) => rewritten,
        Err(err) => {
            return migrate_fail(
                &command,
                Some(&target),
                format,
                "E_CONFIG_MIGRATION",
                &err.to_string(),
                2,
            );
        }
    };
    if let Err(err) = bitty_config::file::parse_lua_config(&rewritten, &source) {
        let message =
            format!("bitty config migrate: rewritten config is invalid ({err}); refusing to write");
        return migrate_fail(
            &command,
            Some(&target),
            format,
            "E_CONFIG_MIGRATION",
            &message,
            2,
        );
    }
    if format == ConfigFormat::Table {
        for change in &changes {
            println!("{}", change.render());
        }
    }
    if dry_run {
        if format == ConfigFormat::Table {
            println!(
                "bitty config migrate: dry run, '{}' not written",
                target.display()
            );
        } else {
            println!(
                "{}",
                config_migrate_envelope(&MigrateReport {
                    command: &command,
                    path: &target,
                    from,
                    to: current,
                    dry_run: true,
                    backup: None,
                    changes: &changes,
                    migrated: false,
                })
            );
        }
        return 0;
    }
    let backup = if want_backup {
        match write_migrate_backup(&target, from) {
            Ok(path) => Some(path),
            Err(message) => {
                return migrate_fail(
                    &command,
                    Some(&target),
                    format,
                    "E_CONFIG_BACKUP",
                    &message,
                    1,
                );
            }
        }
    } else {
        None
    };
    if let Err(message) = replace_config_atomically(&target, &rewritten, |_| Ok(())) {
        return migrate_fail(
            &command,
            Some(&target),
            format,
            "E_CONFIG_WRITE",
            &message,
            1,
        );
    }
    if format == ConfigFormat::Table {
        println!(
            "bitty config migrate: migrated '{}' from config_version {from} to {current}",
            target.display()
        );
        if let Some(backup) = &backup {
            println!("backup: '{}'", backup.display());
        }
    } else {
        println!(
            "{}",
            config_migrate_envelope(&MigrateReport {
                command: &command,
                path: &target,
                from,
                to: current,
                dry_run: false,
                backup: backup.as_deref(),
                changes: &changes,
                migrated: true,
            })
        );
    }
    0
}

/// Copies the current bytes to `<backup_dir>/<file>.bak-<from-version>` (or a
/// numbered suffix when taken) inside `<config_root>/.backups/` using exclusive
/// creation so a recovery copy is never overwritten.
fn write_migrate_backup(target: &std::path::Path, from: u32) -> Result<std::path::PathBuf, String> {
    let previous = std::fs::read(target).map_err(|err| {
        format!(
            "bitty config migrate: cannot read '{}' for backup: {err}",
            target.display()
        )
    })?;
    let backup_dir = crate::init::config_backup_dir_for(target);
    crate::init::ensure_config_backup_dir(&backup_dir).map_err(|err| {
        format!(
            "bitty config migrate: cannot prepare backup directory '{}': {err}",
            backup_dir.display()
        )
    })?;
    let name = target.file_name().map_or_else(
        || String::from("config.lua"),
        |name| name.to_string_lossy().into_owned(),
    );
    for attempt in 0..=MIGRATE_MAX_BACKUP_ATTEMPTS {
        let candidate = if attempt == 0 {
            backup_dir.join(format!("{name}.bak-{from}"))
        } else {
            backup_dir.join(format!("{name}.bak-{from}.{attempt}"))
        };
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(mut file) => {
                use std::io::Write as _;
                file.write_all(&previous).map_err(|err| {
                    format!(
                        "bitty config migrate: cannot write backup '{}': {err}",
                        candidate.display()
                    )
                })?;
                file.sync_all().map_err(|err| {
                    format!(
                        "bitty config migrate: cannot sync backup '{}': {err}",
                        candidate.display()
                    )
                })?;
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "bitty config migrate: cannot create backup '{}': {err}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "bitty config migrate: exhausted {MIGRATE_MAX_BACKUP_ATTEMPTS} backup names in '{}'",
        backup_dir.display()
    ))
}

/// Writes `content` to a unique sibling, syncs it, preserves the target mode,
/// then renames over the target (the rename is the commit point).
///
/// `before_rename` runs after the bytes are durable and before the commit; a
/// test injects a failure there to prove the original file stays intact. On
/// any failure the temporary sibling is removed.
fn replace_config_atomically<F>(
    target: &std::path::Path,
    content: &str,
    before_rename: F,
) -> Result<(), String>
where
    F: FnOnce(&std::path::Path) -> Result<(), String>,
{
    use std::io::Write as _;
    let meta = std::fs::symlink_metadata(target).map_err(|err| {
        format!(
            "bitty config migrate: cannot inspect '{}': {err}",
            target.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "bitty config migrate: refusing to replace symlink '{}'",
            target.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "bitty config migrate: '{}' is not a regular file",
            target.display()
        ));
    }
    let name = target.file_name().map_or_else(
        || String::from("config.lua"),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut temp = None;
    for attempt in 0..MIGRATE_MAX_TEMP_ATTEMPTS {
        let sequence = MIGRATE_TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let candidate = target.with_file_name(format!(
            "{name}.tmp-{}-{sequence}-{attempt}",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temp = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "bitty config migrate: cannot create temporary file beside '{}': {err}",
                    target.display()
                ));
            }
        }
    }
    let Some((temp_path, mut file)) = temp else {
        return Err(format!(
            "bitty config migrate: exhausted temporary names beside '{}'",
            target.display()
        ));
    };
    let result = (|| {
        file.write_all(content.as_bytes()).map_err(|err| {
            format!(
                "bitty config migrate: cannot write '{}': {err}",
                temp_path.display()
            )
        })?;
        file.sync_all().map_err(|err| {
            format!(
                "bitty config migrate: cannot sync '{}': {err}",
                temp_path.display()
            )
        })?;
        drop(file);
        std::fs::set_permissions(&temp_path, meta.permissions()).map_err(|err| {
            format!(
                "bitty config migrate: cannot preserve mode on '{}': {err}",
                temp_path.display()
            )
        })?;
        before_rename(&temp_path)?;
        std::fs::rename(&temp_path, target).map_err(|err| {
            format!(
                "bitty config migrate: cannot replace '{}': {err}",
                target.display()
            )
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// Runs the editor and returns its path/name, or a stable failure.
fn execute_config_edit(args: &Args) -> Result<(std::path::PathBuf, String), (i32, String)> {
    let bitty_config_env = std::env::var("BITTY_CONFIG").ok();
    let explicit = bitty_config::file::resolve_config_explicit(
        args.config_path.as_deref(),
        bitty_config_env.as_deref(),
    );
    let target = match bitty_config::file::probe_config_path(explicit.as_deref()) {
        Some(probed) => probed.path,
        None => {
            return Err((
                2,
                String::from("bitty config edit: no config root ($XDG_CONFIG_HOME or $HOME unset)"),
            ));
        }
    };
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err((
                1,
                format!(
                    "bitty config edit: refusing to edit symlink '{}'",
                    target.display()
                ),
            ));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err((
                1,
                format!(
                    "bitty config edit: '{}' is not a regular file",
                    target.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // MSRV 1.85: no let-chains; nest instead of `if let ... && let ...`.
            if let Some(parent) = target.parent() {
                if let Err(err) = std::fs::create_dir_all(parent) {
                    return Err((
                        1,
                        format!(
                            "bitty config edit: cannot create '{}': {err}",
                            parent.display()
                        ),
                    ));
                }
            }
            // Starter only when missing: exclusive creation refuses raced
            // symlinks and never clobbers existing content.
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .map_err(|err| {
                    (
                        1,
                        format!(
                            "bitty config edit: cannot write '{}': {err}",
                            target.display()
                        ),
                    )
                })?;
            if let Err(err) = file.write_all(starter_init_lua().as_bytes()) {
                return Err((
                    1,
                    format!(
                        "bitty config edit: cannot write '{}': {err}",
                        target.display()
                    ),
                ));
            }
            eprintln!("bitty config edit: created '{}'", target.display());
        }
        Err(err) => {
            return Err((
                1,
                format!(
                    "bitty config edit: cannot inspect '{}': {err}",
                    target.display()
                ),
            ));
        }
    }
    let editor = resolve_editor();
    match std::process::Command::new(&editor).arg(&target).status() {
        Ok(status) if status.success() => Ok((target, editor)),
        Ok(status) => {
            let detail = status.code().map_or_else(
                || String::from("terminated by a signal"),
                |code| format!("status {code}"),
            );
            Err((
                1,
                format!("bitty config edit: editor '{editor}' exited with {detail}"),
            ))
        }
        Err(err) => Err((
            1,
            format!("bitty config edit: cannot run editor '{editor}': {err}"),
        )),
    }
}

/// `bitty config edit` / `+edit-config`: edit, then re-validate in place.
///
/// The command never rewrites the file after the editor exits: a failed
/// validation is reported (exit 2) while the user's bytes stay untouched, so
/// a broken edit is visible and recoverable rather than silently replaced.
fn run_config_edit(args: &Args, format: ConfigFormat) -> i32 {
    let command = config_command_spelling(args, ConfigCommand::Edit);
    let (path, editor) = match execute_config_edit(args) {
        Ok(outcome) => outcome,
        Err((code, message)) => {
            if !message.is_empty() {
                eprintln!("{message}");
            }
            if format == ConfigFormat::Json {
                // Exit 2 is the no-config-root class (a path problem, not an
                // editor failure); every editor failure is exit 1.
                let error_code = if code == 2 {
                    "E_CONFIG_PATH"
                } else {
                    "E_EDITOR_FAILED"
                };
                println!(
                    "{}",
                    config_error_envelope(&command, args, error_code, &message, false)
                );
            }
            return code;
        }
    };
    match load_merged_config(args) {
        Ok(_) => {
            if format == ConfigFormat::Json {
                println!(
                    "{{\"v\":1,\"command\":\"{}\",\"ok\":true,\"result\":{{\"kind\":\"config\",\"valid\":true,\"path\":{},\"editor\":\"{}\",\"diagnostics\":[]}}}}",
                    crate::list::json_escape(&command),
                    config_path_json(Some(path.as_path())),
                    crate::list::json_escape(&editor)
                );
            }
            0
        }
        Err(message) => {
            let message = bounded_message(&message);
            if format == ConfigFormat::Json {
                println!(
                    "{{\"v\":1,\"command\":\"{}\",\"ok\":false,\"error\":{{\"class\":\"config\",\"code\":\"E_CONFIG_INVALID\",\"message\":\"{}\"}},\"result\":{{\"kind\":\"config\",\"valid\":false,\"path\":{},\"editor\":\"{}\",\"diagnostics\":[{{\"severity\":\"error\",\"message\":\"{}\"}}]}}}}",
                    crate::list::json_escape(&command),
                    crate::list::json_escape(&message),
                    config_path_json(Some(path.as_path())),
                    crate::list::json_escape(&editor),
                    crate::list::json_escape(&message)
                );
            }
            eprintln!("bitty config edit: configuration is invalid after editing");
            eprintln!("{message}");
            2
        }
    }
}

/// Derives a [`bitty_runtime::RuntimeConfig`] from the effective config.
///
/// Cell geometry applies the configured breathing room scaled with point size
/// (`font.line_height`/`font.letter_spacing` over the legacy `8x16` base via
/// [`bitty_config::types::FontConfig::default_effective_cell`], `10x22` at
/// 12pt, linearly scaled at other sizes so the cell tracks the harfrust
/// shaped advance — issue #1814);
/// grid/queue geometry stays at compiled defaults; font family/size, scroll
/// speed, selection auto-copy, panel gaps, and hover-focus come from the
/// file/CLI/default chain (already validated by `bitty-config`, so
/// construction is expected to succeed — failures stay fail-closed).
/// Engaged defense-in-depth clamps are collected as warnings (CTX-0482);
/// semantic bounds (scrollback) stay fail-closed.
///
/// CTX-0951: `prefer_light` selects the active half of a dual
/// `appearance.theme` (`true` = light OS appearance, `false` = dark or
/// unknown, the dark-first default). Production passes
/// [`startup_prefer_light`]; the dark-first wrapper below keeps unit tests
/// deterministic while the OS query degrades to `Unknown`.
pub(crate) fn runtime_config_from_effective_for_with_warnings(
    effective: &bitty_config::EffectiveConfig,
    prefer_light: bool,
) -> Result<(bitty_runtime::RuntimeConfig, Vec<String>), String> {
    let mut warnings: Vec<String> = Vec::new();
    let defaults = bitty_runtime::RuntimeConfig::default();
    let (cell_width, cell_height) = effective.font.default_effective_cell();
    // CTX-0177: `bitty-config` validates `0..=MAX_LAYOUT_GAP_CELLS` (u32) and
    // `bitty-runtime` mirrors the bound in u16; the clamp below is
    // defense-in-depth so a future bound drift can never wrap the cast.
    let gaps_in = clamp_in_depth(
        effective.layout.gaps_in,
        u32::from(bitty_runtime::config::MAX_LAYOUT_GAP_CELLS),
        "layout.gaps_in",
        &mut warnings,
    ) as u16;
    let gaps_out = clamp_in_depth(
        effective.layout.gaps_out,
        u32::from(bitty_runtime::config::MAX_LAYOUT_GAP_CELLS),
        "layout.gaps_out",
        &mut warnings,
    ) as u16;
    // CTX-0223: `window.padding` flows file -> effective -> runtime the same
    // way (validated `0..=64` by `bitty-config`; clamped here so a future
    // bound drift can never wrap the cast).
    let window_padding = clamp_in_depth(
        effective.window.padding,
        bitty_runtime::config::MAX_WINDOW_PADDING,
        "window.padding",
        &mut warnings,
    );
    // CTX-0241 S0: `window.radius_px` flows the same way (validated
    // `0..=24` by `bitty-config`; clamped here so a future bound drift can
    // never wrap the cast). S0 is a parsed no-op: stored on the runtime
    // config with zero render effect (default 0 = zero-cost everywhere).
    // CTX-0181: `scrollbar` flows the same way. The mode enum is paired by
    // value (`bitty-runtime` owns no `bitty-config` dependency); the match
    // is total with a fail-closed `hidden` fallback so a future variant
    // drift can never misroute chrome into visibility (upstream
    // `bitty-config` only ever yields `hidden`/`always`/`auto`).
    let scrollbar_mode = match effective.scrollbar.mode.as_str() {
        "always" => bitty_runtime::ScrollbarMode::Always,
        "auto" => bitty_runtime::ScrollbarMode::Auto,
        _ => bitty_runtime::ScrollbarMode::Hidden,
    };
    let scrollbar_width = clamp_in_depth(
        effective.scrollbar.width,
        bitty_runtime::config::MAX_SCROLLBAR_WIDTH_PX,
        "scrollbar.width",
        &mut warnings,
    );
    // CTX-0370: `close_confirm` flows file -> effective -> runtime by value
    // (`bitty-runtime` owns no `bitty-config` dependency); the match is
    // total with a fail-closed `when_busy` fallback so a future variant
    // drift can never disable the gate (upstream only ever yields
    // `always`/`when_busy`/`never`).
    let close_confirm = match effective.close_confirm {
        bitty_config::CloseConfirm::Always => bitty_runtime::CloseConfirmMode::Always,
        bitty_config::CloseConfirm::Never => bitty_runtime::CloseConfirmMode::Never,
        bitty_config::CloseConfirm::WhenBusy => bitty_runtime::CloseConfirmMode::WhenBusy,
    };
    let window_radius_px = clamp_in_depth(
        effective.window.radius_px,
        bitty_runtime::config::MAX_WINDOW_RADIUS_PX,
        "window.radius_px",
        &mut warnings,
    );
    // CTX-0292: Core-owned workspace decoration flows file -> effective ->
    // runtime (`bitty-config` validates the accepted CTX-0118 ranges; the
    // clamps below are defense-in-depth so a future bound drift can never
    // wrap the u16 cast).
    let decoration = bitty_runtime::Decoration::new(
        clamp_in_depth(
            effective.decoration.gaps_in,
            u32::from(bitty_runtime::config::MAX_DECORATION_GAP_PX),
            "decoration.gaps_in",
            &mut warnings,
        ) as u16,
        clamp_in_depth(
            effective.decoration.gaps_out,
            u32::from(bitty_runtime::config::MAX_DECORATION_GAP_PX),
            "decoration.gaps_out",
            &mut warnings,
        ) as u16,
        clamp_in_depth(
            effective.decoration.border,
            u32::from(bitty_runtime::config::MAX_DECORATION_BORDER_PX),
            "decoration.border",
            &mut warnings,
        ) as u16,
        clamp_in_depth(
            effective.decoration.radius,
            u32::from(bitty_runtime::config::MAX_DECORATION_RADIUS_PX),
            "decoration.radius",
            &mut warnings,
        ) as u16,
        clamp_in_depth(
            effective.decoration.content_inset,
            u32::from(bitty_runtime::config::MAX_DECORATION_CONTENT_INSET_PX),
            "decoration.content_inset",
            &mut warnings,
        ) as u16,
    );
    // CTX-0297: `terminal.scrollback` bounds retained history at terminal
    // creation. Unlike the clamped geometry knobs above, an out-of-range
    // value fails closed here (and in `RuntimeConfig::validate`) instead of
    // silently clamping, so a future `bitty-config`/`bitty-runtime` bound
    // drift cannot quietly change retention semantics.
    let scrollback = usize::try_from(effective.terminal.scrollback)
        .map_err(|_| "bitty: terminal.scrollback out of range".to_string())?;
    if scrollback > bitty_runtime::config::MAX_SCROLLBACK_LINES {
        return Err(format!(
            "bitty: terminal.scrollback {} exceeds the supported maximum {}",
            scrollback,
            bitty_runtime::config::MAX_SCROLLBACK_LINES
        ));
    }
    // CTX-0347 (RFC-0001/OQ-042): `~`-anchored background paths are expanded
    // here, at the environment boundary, so `bitty-runtime` stays free of
    // environment reads and the loader only ever sees absolute paths. A
    // `~` path with `$HOME` unset fails closed. Per-`View` rules expand the
    // same way below.
    let background_image = match effective.decoration.background_image.as_deref() {
        Some(path) => Some(expand_home_path(path)?),
        None => None,
    };
    let background_fit = effective.decoration.resolve_background_fit();
    let background_image_roots = effective
        .decoration
        .background_image_roots
        .clone()
        .unwrap_or_default()
        .iter()
        .map(|root| expand_home_path(root))
        .collect::<Result<Vec<_>, String>>()?;
    // CTX-1076 (issue #1815): `~`-anchored window background paths expand at
    // the same environment boundary; trust reuses the decoration roots.
    let window_background_image = match effective.window.background_image.as_deref() {
        Some(path) => Some(expand_home_path(path)?),
        None => None,
    };
    let window_background_fit = effective.window.resolve_background_fit();
    let window_background_opacity = effective.window.resolve_background_opacity();
    let window_background_position = effective.window.resolve_background_position();
    let view_appearance = effective
        .views
        .iter()
        .map(|entry| {
            let background_image = match entry.overrides.background_image.as_deref() {
                Some(path) => Some(expand_home_path(path)?),
                None => None,
            };
            Ok(bitty_runtime::ViewAppearanceRule {
                selector: entry.selector.canonical(),
                border_color: entry.overrides.border_color.map(|c| c.0),
                border_color_focused: entry.overrides.border_color_focused.map(|c| c.0),
                border_color_idle: entry.overrides.border_color_idle.map(|c| c.0),
                border_width: entry.overrides.border_width,
                border_width_focused: entry.overrides.border_width_focused,
                border_width_idle: entry.overrides.border_width_idle,
                background_image,
                background_fit: entry
                    .overrides
                    .background_fit
                    .map(|f| f.as_str().to_string()),
                // CTX-1161 S2: the per-`View` style quartet rides the same
                // rule in canonical form. Colors are already `Rgba8` bytes;
                // bounds were enforced fail-closed in `bitty-config` and are
                // mirrored by `RuntimeConfig::validate`.
                glow_color: entry.overrides.glow_color.map(|c| c.0),
                glow_width: entry.overrides.glow_width,
                background_tint: entry.overrides.background_tint.map(|c| c.0),
                background_tint_strength: entry.overrides.background_tint_strength,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    bitty_runtime::RuntimeConfig::new(
        defaults.cols,
        defaults.rows,
        cell_width,
        cell_height,
        defaults.cold_queue_capacity,
        effective.font.family.clone(),
        effective.font.size,
        effective.terminal.scroll_lines_per_notch,
        effective.terminal.scroll_pixels_per_notch,
        effective.selection.auto_copy,
        gaps_in,
        gaps_out,
        window_padding,
        window_radius_px,
        scrollbar_mode,
        scrollbar_width,
    )
    .map(|mut cfg| {
        // CTX-0260: hover-focus flows file -> effective -> runtime the same
        // way (booleans are total; default off preserves click-to-focus).
        cfg.focus_follows_mouse = effective.mouse.focus_follows_mouse;
        // CTX-0334: the dwell delay flows the same way. `bitty-config`
        // already bounds it fail-closed; clamp here as defense-in-depth so
        // a future bound drift can never exceed the runtime's timer bound.
        cfg.focus_follows_mouse_delay =
            std::time::Duration::from_millis(u64::from(clamp_in_depth(
                effective.mouse.focus_follows_mouse_delay_ms,
                bitty_runtime::config::MAX_FOCUS_FOLLOWS_MOUSE_DELAY_MS,
                "mouse.focus_follows_mouse_delay_ms",
                &mut warnings,
            )));
        // Issue #2474: button bindings flow file -> effective -> runtime the
        // same way. The runtime queues the configured action and the app runs
        // it through the shared chrome dispatcher; no paste is implicit.
        cfg.mouse_right = effective.mouse.right.clone();
        cfg.mouse_middle = effective.mouse.middle.clone();
        // CTX-0370: the close-confirmation mode rides the validated runtime
        // config (same post-construction pattern as hover-focus).
        cfg.close_confirm = close_confirm;
        // Issue #2475: `terminal.page_scroll_percent` rides the validated
        // runtime config (same post-construction pattern as hover-focus);
        // `bitty-config` and `RuntimeConfig::validate` both enforce
        // `10..=100`.
        cfg.page_scroll_percent = effective.terminal.page_scroll_percent;
        // CTX-0292: Core-owned workspace decoration is carried onto the
        // validated runtime config (same post-construction pattern as
        // `focus_follows_mouse`).
        cfg.decoration = decoration;
        // CTX-0979: Core draws no workspace display. `workspace.show_bar`
        // and `workspace.bar.edge` stay accepted in `bitty-config` for the
        // bar plugin; Core carries no visibility or edge state.
        // CTX-0340: resolve the focused/idle outline pair from the theme
        // token / `decoration.border_color` / explicit pair and carry it onto
        // the runtime config. The `bitty-config` validation already enforced
        // AC-1/AC-2 fail-closed against the same theme background.
        // CTX-0392: the effective theme folds in `appearance.colors` when
        // present (preset tokens, custom background/ANSI), so outlines and
        // the runtime palette stay on the same ground.
        // CTX-0951: dual themes resolve to the half matching `prefer_light`
        // (production passes the startup OS query; dark-first while it
        // degrades to Unknown).
        let theme = effective.effective_theme_for(prefer_light);
        let outline = effective.decoration.resolve_outline(&theme);
        cfg.outline_focused = outline.focused.0;
        cfg.outline_idle = outline.idle.0;
        // CTX-0344 (RFC-0001/OQ-045): resolve the focus/idle outline-width
        // pair (`decoration.border` -> `decoration.border_width` -> explicit
        // pair). Bounds were already enforced fail-closed in `bitty-config`;
        // clamp as defense-in-depth so a future bound drift cannot exceed the
        // runtime's own bound.
        let widths = effective.decoration.resolve_outline_width();
        cfg.outline_width_focused = Some(
            widths
                .focused
                .min(bitty_runtime::config::MAX_OUTLINE_WIDTH_PX),
        );
        cfg.outline_width_idle = Some(widths.idle.min(bitty_runtime::config::MAX_OUTLINE_WIDTH_PX));
        // CTX-0343 (RFC-0001/OQ-041): carry the per-`View` override rules
        // onto the runtime config in canonical selector form. `bitty-config`
        // enforces the grammar, field bounds, and the per-`View` AC-1/AC-2
        // contract for every resolvable target during merge/reconcile; the
        // runtime mirrors the selector/width bounds and repeats the AC-1/AC-2
        // check on first match (View creation/bind/move) so a previously
        // inert `ws:`/`view:` entry also fails closed. `bitty-config` cannot
        // be named here, so the rule is rebuilt from the public `ViewOverride`
        // accessors by value. CTX-0347: the same map carries the expanded
        // background-image leaf and the accepted fit spelling.
        cfg.view_appearance = view_appearance;
        // CTX-0347 (RFC-0001/OQ-042): carry the global background image/fit
        // and the deny-by-default approved-root list. `Runtime::new` loads
        // every configured image fail-closed (and `bitty config check` runs
        // the same pipeline via `validate_background_images`), so a bad
        // path/format/bound never reaches the present path.
        cfg.background_image = background_image;
        cfg.background_fit = background_fit.as_str().to_string();
        cfg.background_image_roots = background_image_roots;
        // CTX-1161 S2: carry the merged global style surface
        // (`appearance.style` glow/shadow/fade plus the `decoration` tint
        // pair) onto the runtime config. Bounds were already enforced
        // fail-closed in `bitty-config`; `RuntimeConfig::validate` mirrors
        // them so a direct construction cannot arm an unbounded value.
        // Consumed by the S3 present path (CTX-1162).
        let empty_style = bitty_config::StyleConfig::default();
        let global_style = effective.appearance.style.as_ref().unwrap_or(&empty_style);
        cfg.style_glow_color = global_style.glow_color.map(|c| c.0);
        cfg.style_glow_width = global_style
            .glow_width
            .unwrap_or(bitty_runtime::config::DEFAULT_STYLE_GLOW_WIDTH);
        cfg.style_shadow_color = global_style.shadow_color.map(|c| c.0);
        cfg.style_shadow_offset_x = global_style
            .shadow_offset_x
            .unwrap_or(bitty_runtime::config::DEFAULT_STYLE_SHADOW_OFFSET);
        cfg.style_shadow_offset_y = global_style
            .shadow_offset_y
            .unwrap_or(bitty_runtime::config::DEFAULT_STYLE_SHADOW_OFFSET);
        cfg.style_fade_unfocused = global_style
            .fade_unfocused
            .unwrap_or(bitty_runtime::config::DEFAULT_STYLE_FADE_UNFOCUSED);
        cfg.background_tint = effective.decoration.background_tint.map(|c| c.0);
        cfg.background_tint_strength = effective
            .decoration
            .background_tint_strength
            .unwrap_or(bitty_runtime::config::DEFAULT_STYLE_TINT_STRENGTH);
        // CTX-1076 (issue #1815): carry the window background image and its
        // placement (`background_fit` cover/contain/tile vocabulary,
        // `background_opacity` dim, `background_position`). `Runtime::new`
        // loads it fail-closed through the same BG-1..BG-5 pipeline.
        cfg.window_background_image = window_background_image;
        cfg.window_background_fit = window_background_fit.as_str().to_string();
        cfg.window_background_opacity = window_background_opacity;
        cfg.window_background_position = window_background_position.as_str().to_string();
        cfg.floating = bitty_runtime::FloatingPanelConfig::from_config(&effective.floating);
        // Issue #3205: resolve named scratchpad definitions against the same
        // global floating defaults (per-field inheritance happens here, once).
        cfg.scratchpads = effective
            .scratchpads
            .iter()
            .map(|entry| bitty_runtime::ScratchpadSpec::from_config(entry, &effective.floating))
            .collect();
        // CTX-0355: carry the same resolved preset's terminal palette
        // (background/foreground/cursor/selection + 16 ANSI) onto the runtime
        // config so the default-path renderer and clear color follow
        // `appearance.theme` instead of the hardcoded Bitty Dark fallback.
        // CTX-0392: when `appearance.colors` is present the custom palette
        // replaces the preset's chrome/ANSI (same fixed shape, validated
        // hex, 16 entries); outline tokens stay preset-owned.
        // CTX-0951: dual themes resolve to the half matching `prefer_light`
        // (previously `resolve_theme` on the raw dual string fell back to
        // Bitty Dark instead of the dark half).
        // CTX-1395 (issue #2333): both paths resolve through the same merged
        // `Theme`, so a custom palette and a preset feed `ThemePalette` from
        // one mapping. A future theme-owned role cannot be silently dropped
        // on the custom path, and "preset is shorthand over the same roles"
        // stays true by construction.
        cfg.theme = bitty_runtime::ThemePalette::from_theme(&theme);
        // CTX-0381/CTX-0392: mark the palette as user-resolved so OSC 10/11
        // and OSC 4 queries are answered from it; headless/unit configs keep
        // the false default and stay silent (no reply before theme
        // resolution).
        cfg.theme_resolved = true;
        // RFC-0002 (CTX-0341): map the resolved effective animation contract
        // onto the runtime policy. Durations are already bounded by
        // `bitty-config` (fail-closed `0..=500`); `spring` was already mapped
        // to `ease_in_out` by the resolver. `safe_mode` is encoded into the
        // effective durations (`with_safe_decoration` zeroes them), so the
        // runtime policy needs no separate flag here.
        cfg.animations = animation_policy_from_effective(effective);
        // CTX-0297: effective `terminal.scrollback` is carried the same way;
        // terminal creation captures it as the retention cap.
        cfg.scrollback = scrollback;
        // CTX-0953 (PX-4571): effective `font.fallback` rides the validated
        // runtime config the same way (already bounded fail-closed by
        // `bitty-config`; `RuntimeConfig::validate` mirrors the bounds).
        // Without this the production rasterizer chain always saw the
        // default empty tier.
        cfg.font_fallback = effective.font.fallback.clone();
        // CTX-1607: carry the effective OpenType feature overrides and the
        // programming-ligature policy to the shaped default path. The
        // effective config is already validated (tag shape, value, entry
        // bound); a malformed entry here would be upstream drift, so it is
        // dropped rather than aborting startup (`RuntimeConfig::validate`
        // still enforces the entry bound).
        cfg.font_features = effective
            .font
            .features
            .iter()
            .filter_map(|raw| bitty_config::types::OpenTypeFeature::parse(raw).ok())
            .collect();
        cfg.disable_ligatures = effective.font.disable_ligatures;
        // CTX-1607: startup-only text-stack escape hatch. An invalid value
        // stays on `auto` and is reported through the warning channel.
        let (text_stack, stack_warning) = bitty_runtime::TextStackPreference::from_env_value(
            std::env::var(bitty_runtime::TEXT_STACK_ENV).ok().as_deref(),
        );
        cfg.text_stack = text_stack;
        if let Some(reason) = stack_warning {
            warnings.push(format!(
                "bitty: {}: {reason} — using auto",
                bitty_runtime::TEXT_STACK_ENV
            ));
        }
        // CTX-0756 (issue #1359): `terminal.cursor_style` flows file ->
        // effective -> runtime by value (`bitty-runtime` owns no
        // `bitty-config` dependency); the match is total with a fail-closed
        // `Default` fallback so a future variant drift can never misroute
        // the pane seed into a shape the renderer does not know (upstream
        // `bitty-config` only ever yields the seven `DECSCUSR` spellings).
        cfg.cursor_style = match effective.terminal.cursor_style {
            bitty_config::CursorStyle::BlinkingBlock => bitty_vt::CursorStyle::BlinkingBlock,
            bitty_config::CursorStyle::SteadyBlock => bitty_vt::CursorStyle::SteadyBlock,
            bitty_config::CursorStyle::BlinkingUnderline => {
                bitty_vt::CursorStyle::BlinkingUnderline
            }
            bitty_config::CursorStyle::SteadyUnderline => bitty_vt::CursorStyle::SteadyUnderline,
            bitty_config::CursorStyle::BlinkingBar => bitty_vt::CursorStyle::BlinkingBar,
            bitty_config::CursorStyle::SteadyBar => bitty_vt::CursorStyle::SteadyBar,
            bitty_config::CursorStyle::Default => bitty_vt::CursorStyle::Default,
        };
        // CTX-0756 (issue #1359): `terminal.bell` flows the same way; the
        // match is total with a fail-closed `Visual` fallback so a future
        // variant drift can never silence the bell into `Off` (upstream
        // only ever yields `off`/`visual`/`audible`/`both`).
        cfg.bell_mode = match effective.terminal.bell {
            bitty_config::BellMode::Off => bitty_runtime::BellMode::Off,
            bitty_config::BellMode::Audible => bitty_runtime::BellMode::Audible,
            bitty_config::BellMode::Both => bitty_runtime::BellMode::Both,
            bitty_config::BellMode::Visual => bitty_runtime::BellMode::Visual,
        };
        // CTX-1609: the East Asian Ambiguous width policy crosses the same
        // boundary by value; the total match fails closed to the narrow
        // default if a future variant drifts upstream.
        cfg.ambiguous_width = match effective.terminal.ambiguous_width {
            bitty_config::AmbiguousWidth::Narrow => bitty_term_state::AmbiguousWidth::Narrow,
            bitty_config::AmbiguousWidth::Wide => bitty_term_state::AmbiguousWidth::Wide,
        };
        // CTX-1612: paint-time BiDi policy; off keeps every painted column
        // identical to the pre-BiDi renderer.
        cfg.bidi = matches!(effective.terminal.bidi, bitty_config::BidiMode::On);
        (cfg, warnings)
    })
    .map_err(|err| format!("bitty: invalid effective config for runtime: {err}"))
}

/// Dark-first [`runtime_config_from_effective_for_with_warnings`] wrapper.
///
/// Test-only determinism shim (while the OS query degrades to `Unknown`):
/// production calls the `_for` form with [`startup_prefer_light`].
#[cfg(test)]
pub(crate) fn runtime_config_from_effective_with_warnings(
    effective: &bitty_config::EffectiveConfig,
) -> Result<(bitty_runtime::RuntimeConfig, Vec<String>), String> {
    runtime_config_from_effective_for_with_warnings(effective, false)
}

/// [`runtime_config_from_effective_with_warnings`] with engaged
/// defense-in-depth clamps reported on stderr through the log gate
/// (CTX-0482, issue #763). Values keep their clamp semantics, so an
/// engaged clamp is a visible warning naming the key, never a silent
/// normalization.
///
/// Test-only dark-first wrapper; production calls the `_for` form with
/// [`startup_prefer_light`] (CTX-0951).
#[cfg(test)]
pub(crate) fn runtime_config_from_effective(
    effective: &bitty_config::EffectiveConfig,
) -> Result<bitty_runtime::RuntimeConfig, String> {
    runtime_config_from_effective_for(effective, false)
}

/// Appearance-aware `runtime_config_from_effective` (CTX-0951).
///
/// Same mapping but a dual `appearance.theme` resolves to the half matching
/// `prefer_light` (`true` = light OS appearance). Production passes
/// [`startup_prefer_light`].
pub(crate) fn runtime_config_from_effective_for(
    effective: &bitty_config::EffectiveConfig,
    prefer_light: bool,
) -> Result<bitty_runtime::RuntimeConfig, String> {
    let (config, warnings) =
        runtime_config_from_effective_for_with_warnings(effective, prefer_light)?;
    for warning in warnings {
        crate::logging::warn(move || warning);
    }
    Ok(config)
}

/// Defense-in-depth clamp (CTX-0482): `bitty-config` already validated the
/// value, so a clamp that engages means upstream bound drift. The value is
/// still bounded (never a wrapped cast), but the engaged key is named in
/// `warnings` instead of changing silently.
fn clamp_in_depth<T: Ord + Copy + std::fmt::Display>(
    value: T,
    max: T,
    key: &str,
    warnings: &mut Vec<String>,
) -> T {
    if value > max {
        warnings.push(format!(
            "bitty: {key} = {value} exceeds the runtime bound {max} — clamped (upstream validation drift)"
        ));
        max
    } else {
        value
    }
}

/// Maps the resolved `bitty-config` animation contract onto the runtime
/// policy (RFC-0002, CTX-0341; CTX-0967 adds the move/resize/drag leaves).
///
/// Durations are clamped defensively to the accepted `0..=500` ms hard bound
/// (already enforced fail-closed by `bitty-config`), and `spring` easings are
/// resolved to `ease_in_out` at the boundary so the runtime engine has no
/// deferred curve. `safe_mode` and `platform_reduced` are left false here:
/// safe mode is already encoded as zero effective durations, and the platform
/// reduced-motion signal is owned by the app/embedder (no platform query
/// exists in this slice, documented as an honest gap in RFC-0002 verification).
fn animation_policy_from_effective(
    effective: &bitty_config::EffectiveConfig,
) -> bitty_runtime::AnimationPolicy {
    use bitty_config::types::AnimationEasing as CEasing;
    let map_curve = |e: CEasing| match e.resolved() {
        CEasing::Linear => bitty_runtime::AnimationCurve::Linear,
        CEasing::EaseIn => bitty_runtime::AnimationCurve::EaseIn,
        CEasing::EaseOut => bitty_runtime::AnimationCurve::EaseOut,
        CEasing::EaseInOut | CEasing::Spring => bitty_runtime::AnimationCurve::EaseInOut,
    };
    let reduced = match effective.animations.reduced_motion {
        bitty_config::types::ReducedMotion::Always => bitty_runtime::ReducedMotionMode::Always,
        bitty_config::types::ReducedMotion::Never => bitty_runtime::ReducedMotionMode::Never,
        bitty_config::types::ReducedMotion::Auto => bitty_runtime::ReducedMotionMode::Auto,
    };
    let clamped = |ms: u32| ms.min(bitty_runtime::config::MAX_ANIMATION_DURATION_MS);
    bitty_runtime::AnimationPolicy {
        enabled: effective.animations.enabled,
        duration_ms: [
            clamped(effective.animations.duration_ms.open),
            clamped(effective.animations.duration_ms.close),
            clamped(effective.animations.duration_ms.focus),
            clamped(effective.animations.duration_ms.workspace),
            clamped(effective.animations.duration_ms.r#move),
            clamped(effective.animations.duration_ms.resize),
            clamped(effective.animations.duration_ms.drag),
        ],
        curves: [
            map_curve(effective.animations.easing.open),
            map_curve(effective.animations.easing.close),
            map_curve(effective.animations.easing.focus),
            map_curve(effective.animations.easing.workspace),
            map_curve(effective.animations.easing.r#move),
            map_curve(effective.animations.easing.resize),
            map_curve(effective.animations.easing.drag),
        ],
        reduced_motion: reduced,
        safe_mode: false,
        platform_reduced: false,
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use bitty_config::EffectiveConfig;

    /// Builds the app bundle for a valid-config control without touching the
    /// filesystem or process environment.
    fn app_config(effective: EffectiveConfig) -> AppConfig {
        let (theme, resolution) = bitty_config::theme::resolve_selection_with_status(
            effective.appearance.theme.as_deref(),
            false,
        );
        AppConfig {
            effective,
            file_path: None,
            profile_name: None,
            profile_path: None,
            theme_name: theme.name.to_string(),
            resolution,
            source: "default",
        }
    }

    /// Unique scratch directory for classifier tests (no sleeps).
    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bitty-ctx1339-unit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn atomic_migration_write_failure_leaves_original_intact() {
        let dir = scratch_dir("migrate-atomic-fail");
        let path = dir.join("init.lua");
        let original = "return { font = { family = \"Mono\" } }\n";
        std::fs::write(&path, original).expect("write original");
        let error = replace_config_atomically(
            &path,
            "return { config_version = 1, font = { family = \"Mono\" } }\n",
            |_| Err(String::from("injected before rename")),
        )
        .expect_err("injected failure must surface");
        assert!(error.contains("injected before rename"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&path).expect("original still readable"),
            original,
            "the original file must stay byte-identical"
        );
        let leftovers = std::fs::read_dir(&dir)
            .expect("scratch dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftovers, 0, "the temporary sibling must be removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_migration_write_preserves_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch_dir("migrate-atomic-mode");
        let path = dir.join("init.lua");
        std::fs::write(&path, "return {}\n").expect("write original");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("set mode");
        replace_config_atomically(&path, "return { config_version = 1 }\n", |_| Ok(()))
            .expect("atomic write");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o640, "the replacement keeps the original mode");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn config_migrate_and_edit_refuse_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = scratch_dir("migrate-edit-symlinks");
        let real_cfg = dir.join("real-init.lua");
        std::fs::write(&real_cfg, "return {}\n").expect("write real config");
        let link_cfg = dir.join("link-init.lua");
        symlink(&real_cfg, &link_cfg).expect("symlink config");

        // 1. `read_migrate_source` and `replace_config_atomically` refuse symlinks.
        let read_err =
            read_migrate_source(&link_cfg).expect_err("read_migrate_source must refuse symlink");
        assert!(read_err.contains("symlink"), "{read_err}");
        let replace_err =
            replace_config_atomically(&link_cfg, "return { config_version = 1 }\n", |_| Ok(()))
                .expect_err("replace_config_atomically must refuse symlink");
        assert!(replace_err.contains("symlink"), "{replace_err}");
        assert!(
            std::fs::symlink_metadata(&link_cfg)
                .expect("link still exists")
                .file_type()
                .is_symlink(),
            "symlink must not be replaced by a regular file"
        );

        // 2. `execute_config_edit` refuses both existing and dangling symlinks
        // without creating the dangling target.
        let mut edit_existing = Args::new();
        edit_existing.config_path = Some(link_cfg.to_string_lossy().into_owned());
        let (code, msg) =
            execute_config_edit(&edit_existing).expect_err("existing symlink must be refused");
        assert_eq!(code, 1);
        assert!(msg.contains("symlink"), "{msg}");

        let dangling_target = dir.join("dangling-target.lua");
        let dangling_link = dir.join("dangling-init.lua");
        symlink(&dangling_target, &dangling_link).expect("dangling symlink");
        let mut edit_dangling = Args::new();
        edit_dangling.config_path = Some(dangling_link.to_string_lossy().into_owned());
        let (code, msg) =
            execute_config_edit(&edit_dangling).expect_err("dangling symlink must be refused");
        assert_eq!(code, 1);
        assert!(msg.contains("symlink"), "{msg}");
        assert!(
            !dangling_target.exists(),
            "dangling symlink target must never be created by config edit"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_version_line_reports_migration_only_when_older() {
        assert_eq!(
            config_version_line(None),
            "config_version 0 (migration available: bitty config migrate)"
        );
        assert_eq!(
            config_version_line(Some(bitty_config::CURRENT_CONFIG_VERSION)),
            "config_version 1 (current)"
        );
    }

    #[test]
    fn config_format_accepts_table_and_json_and_rejects_unknown() {
        let mut args = Args::new();
        assert_eq!(config_format(&args).unwrap(), ConfigFormat::Table);
        args.config_format = Some(String::from("json"));
        assert_eq!(config_format(&args).unwrap(), ConfigFormat::Json);
        args.config_format = Some(String::from("JSONL"));
        assert_eq!(config_format(&args).unwrap(), ConfigFormat::Json);
        args.config_format = Some(String::from("yaml"));
        let error = config_format(&args).unwrap_err();
        assert!(error.contains("unknown --format"), "{error}");
        args.config_format = Some("x".repeat(64));
        assert!(config_format(&args).is_err());
    }

    #[test]
    fn config_command_spelling_keeps_alias_and_canonical_forms() {
        let mut args = Args::new();
        assert_eq!(
            config_command_spelling(&args, ConfigCommand::Show),
            "config show"
        );
        args.plus_action = Some(crate::plus::PlusAction::ShowConfig);
        assert_eq!(
            config_command_spelling(&args, ConfigCommand::Show),
            "+show-config"
        );
    }

    #[test]
    fn bounded_message_never_splits_a_character() {
        let raw = "é".repeat(MAX_CONFIG_MESSAGE_BYTES);
        let bounded = bounded_message(&raw);
        assert!(bounded.len() <= MAX_CONFIG_MESSAGE_BYTES + 3);
        assert!(bounded.ends_with("..."));
        assert!(bounded.is_char_boundary(bounded.len() - 3));
        // Under the bound, the message is unchanged.
        assert_eq!(bounded_message("short"), "short");
    }

    #[test]
    fn first_start_broken_config_uses_builtin_defaults_and_reports_diagnostics() {
        let broken = String::from("bitty: invalid config file '/xdg/bitty/init.lua': syntax error");
        let startup = resolve_startup_config(Err(LoadFailure::recoverable(broken.clone())), true)
            .expect("first start must proceed with the built-in config");

        assert_eq!(
            startup.app.effective,
            EffectiveConfig::default(),
            "the fallback must be the unmodified CoreDefaults plan"
        );
        assert_eq!(startup.app.source, "default");
        assert!(startup.app.file_path.is_none());
        assert!(startup.app.profile_name.is_none());
        let diagnostics = startup
            .diagnostics
            .expect("fallback must report diagnostics");
        assert!(diagnostics.contains(&broken), "diagnostics: {diagnostics}");
        assert!(
            diagnostics.contains("first start"),
            "diagnostics: {diagnostics}"
        );
        assert!(
            diagnostics.contains("built-in defaults"),
            "diagnostics: {diagnostics}"
        );
    }

    #[test]
    fn later_failure_with_a_last_good_plan_stays_fail_closed() {
        let broken = String::from("bitty: invalid config file '/xdg/bitty/init.lua': syntax error");
        match resolve_startup_config(Err(LoadFailure::recoverable(broken.clone())), false) {
            Ok(_) => panic!("an existing plan must be retained, never replaced by built-ins"),
            Err(error) => assert_eq!(error, broken),
        }
    }

    #[test]
    fn first_start_fatal_load_errors_stay_fail_closed() {
        // Classification, not a fabricated LoadFailure: a CLI-layer merge
        // error stays fatal even though first start has no last-good plan.
        let err = bitty_config::ConfigError::validation("appearance.theme", "unknown theme 'x'");
        let failure = classify_merge_failure(&err, None, None, false);
        let message = failure.message.clone();
        match resolve_startup_config(Err(failure), true) {
            Ok(_) => panic!("a CLI-layer failure must never fall back to built-ins"),
            Err(error) => assert_eq!(error, message),
        }
    }

    #[test]
    fn merge_failure_attribution_never_blames_a_valid_user_file() {
        let err = bitty_config::ConfigError::validation("appearance.theme", "unknown theme 'x'");
        let file = std::path::Path::new("/xdg/bitty/init.lua");
        let profile = std::path::Path::new("/xdg/bitty/profiles/bad.lua");

        // CLI error while a valid file participates: file is not causal.
        let cli = classify_merge_failure(&err, Some(file), None, false);
        assert!(!cli.fallback_allowed, "{}", cli.message);
        assert!(
            cli.message.starts_with("bitty: invalid --theme:"),
            "{}",
            cli.message
        );

        // Profile error while a valid file participates: attributed to the
        // profile, never to the file.
        let profile_failure = classify_merge_failure(&err, Some(file), Some(profile), false);
        assert!(
            !profile_failure.fallback_allowed,
            "{}",
            profile_failure.message
        );
        assert!(
            profile_failure.message.contains("invalid profile"),
            "{}",
            profile_failure.message
        );
        assert!(
            profile_failure.message.contains("profiles/bad.lua"),
            "{}",
            profile_failure.message
        );

        // A re-merge without the user layer succeeded: the file is causal.
        let broken = classify_merge_failure(&err, Some(file), None, true);
        assert!(broken.fallback_allowed, "{}", broken.message);
        assert!(broken.message.contains("init.lua"), "{}", broken.message);
    }

    #[test]
    fn classifier_marks_a_present_broken_file_recoverable() {
        let dir = scratch_dir("broken-file");
        let path = dir.join("init.lua");
        std::fs::write(&path, "return { font = }\n").expect("write broken init.lua");
        let mut args = Args::new();
        args.config_path = Some(path.to_string_lossy().into_owned());

        let failure = resolve_app_config(&args)
            .err()
            .expect("a present-but-broken file must fail to load");
        assert!(failure.fallback_allowed, "{}", failure.message);
        assert!(
            failure.message.contains("invalid config file"),
            "{}",
            failure.message
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifier_keeps_a_missing_explicit_path_fatal() {
        let dir = scratch_dir("missing-path");
        let mut args = Args::new();
        args.config_path = Some(dir.join("missing.lua").to_string_lossy().into_owned());

        let failure = resolve_app_config(&args)
            .err()
            .expect("an explicitly missing path must fail");
        assert!(!failure.fallback_allowed, "{}", failure.message);
        assert!(failure.message.contains("not found"), "{}", failure.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifier_keeps_invalid_cli_theme_fatal_with_a_valid_file() {
        let dir = scratch_dir("bad-theme");
        let path = dir.join("init.lua");
        std::fs::write(&path, "return { appearance = { theme = \"dracula\" } }\n")
            .expect("write valid init.lua");
        let mut args = Args::new();
        args.config_path = Some(path.to_string_lossy().into_owned());
        args.theme = Some(String::from("not-a-theme"));

        let failure = resolve_app_config(&args)
            .err()
            .expect("an unknown --theme must fail closed");
        assert!(!failure.fallback_allowed, "{}", failure.message);
        assert!(
            failure.message.contains("invalid --theme"),
            "{}",
            failure.message
        );
        assert!(
            failure.message.contains("appearance.theme"),
            "{}",
            failure.message
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn valid_config_is_returned_unchanged() {
        let mut effective = EffectiveConfig::default();
        effective.font.size = 15.0;
        let startup = resolve_startup_config(
            Ok((app_config(effective.clone()), StartupDiagnostics::default())),
            true,
        )
        .expect("valid config must load");
        assert_eq!(startup.app.effective, effective);
        assert!(startup.diagnostics.is_none());
    }

    #[test]
    fn retired_toggle_help_binding_keeps_the_rest_of_the_table() {
        // CTX-1784: `toggle_help` / `show_help` are retired action spellings.
        // A config that kept the old default must keep every OTHER binding:
        // `config check` exits 0 (not 2), only the retired bindings are
        // dropped, and each drop is reported with the migration diagnostic.
        let dir = scratch_dir("retired-toggle-help");
        let path = dir.join("init.lua");
        std::fs::write(
            &path,
            concat!(
                "return { keymaps = {\n",
                "  { chord = \"alt+`\", action = \"toggle_help\", context = \"global\" },\n",
                "  { chord = \"ctrl+alt+1\", action = \"focus:1\", context = \"global\" },\n",
                "  { chord = \"ctrl+alt+2\", action = \"show_help\", context = \"global\" },\n",
                "} }\n"
            ),
        )
        .expect("write init.lua");
        let mut args = Args::new();
        args.config_path = Some(path.to_string_lossy().into_owned());

        // The exact command the review proved exited 2.
        let code = run_config_subcommand(ConfigCommand::Check, &args);
        assert_eq!(
            code, 0,
            "a retired keymap spelling must not fail `bitty config check`"
        );

        let loaded = load_merged_config_typed(&args).expect("strict load passes");
        assert_eq!(
            loaded.merged.effective.keymaps.len(),
            1,
            "only the live sibling binding survives"
        );
        assert_eq!(loaded.merged.effective.keymaps[0].action, "focus:1");
        let reported: Vec<&str> = loaded
            .diagnostics
            .lines
            .iter()
            .map(String::as_str)
            .filter(|line| line.contains("retired keymap binding"))
            .collect();
        assert_eq!(reported.len(), 2, "{:?}", loaded.diagnostics.lines);
        assert!(
            reported.iter().any(|line| line.contains("toggle_help")),
            "{reported:?}"
        );
        assert!(
            reported.iter().any(|line| line.contains("show_help")),
            "{reported:?}"
        );
        for line in &reported {
            assert!(
                line.contains("bitty-terminal.help"),
                "the drop must point at the replacement plugin: {line}"
            );
        }

        // The startup path keeps the same live binding and reports the same
        // drops instead of salvaging the whole `keymaps` table.
        let (startup, startup_diagnostics) =
            resolve_app_config_in(&args, LoadMode::Startup).expect("startup load passes");
        assert_eq!(
            startup.effective.keymaps.len(),
            1,
            "startup keeps every non-retired binding"
        );
        assert!(
            startup_diagnostics
                .lines
                .iter()
                .any(|line| line.contains("toggle_help") && line.contains("bitty-terminal.help")),
            "{:?}",
            startup_diagnostics.lines
        );
        assert!(
            !startup_diagnostics
                .lines
                .iter()
                .any(|line| line.contains("ignoring 'keymaps'")),
            "the table must not be salvaged: {:?}",
            startup_diagnostics.lines
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_salvages_invalid_table_and_keeps_valid_layers() {
        // CTX-1490 (issue #2580): startup drops only the invalid table and
        // keeps the valid tables from the same file. Strict `config check`
        // still reports the exact field path.
        let dir = scratch_dir("salvage-table");
        let path = dir.join("init.lua");
        std::fs::write(
            &path,
            concat!(
                "return { font = { family = \"Mono\", size = 13.0 },",
                " window = { opacity = 2.0, padding = 8 } }"
            ),
        )
        .expect("write init.lua");
        let mut args = Args::new();
        args.config_path = Some(path.to_string_lossy().into_owned());

        let strict = resolve_app_config(&args)
            .err()
            .expect("strict load must reject the invalid window table");
        assert!(
            strict.message.contains("window.opacity"),
            "{}",
            strict.message
        );

        let (app, diagnostics) = resolve_app_config_in(&args, LoadMode::Startup)
            .expect("startup must salvage the invalid table");
        assert_eq!(app.effective.font.family, "Mono");
        assert_eq!(app.effective.font.size, 13.0);
        assert_eq!(
            app.effective.window.opacity,
            bitty_config::types::DEFAULT_WINDOW_OPACITY,
            "the invalid table must fall back to the built-in default"
        );
        let rendered = diagnostics.render().expect("diagnostic expected");
        assert!(rendered.contains("window"), "{rendered}");
        assert!(rendered.contains("init.lua"), "{rendered}");
        assert!(
            rendered.contains("ignored; using defaults and remaining layers"),
            "{rendered}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_partial_window_table_is_valid() {
        // The exact owner shape from #2580: `window = { opacity = ... }`
        // without `padding` loads on both the strict and startup paths.
        let dir = scratch_dir("partial-window");
        let path = dir.join("init.lua");
        std::fs::write(&path, "return { window = { opacity = 0.9 } }\n").expect("write init.lua");
        let mut args = Args::new();
        args.config_path = Some(path.to_string_lossy().into_owned());

        let (app, diagnostics) =
            resolve_app_config_in(&args, LoadMode::Startup).expect("partial window must load");
        assert!((app.effective.window.opacity - 0.9).abs() < f32::EPSILON);
        assert_eq!(
            app.effective.window.padding,
            bitty_config::types::DEFAULT_WINDOW_PADDING
        );
        assert!(
            diagnostics.render().is_none(),
            "valid config is not a diagnostic"
        );
        assert!(
            resolve_app_config(&args).is_ok(),
            "strict check must accept it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_drops_a_syntax_invalid_layer_and_continues() {
        let dir = scratch_dir("syntax");
        let path = dir.join("init.lua");
        std::fs::write(&path, "return { window = }\n").expect("write init.lua");
        let mut args = Args::new();
        args.config_path = Some(path.to_string_lossy().into_owned());

        let (app, diagnostics) =
            resolve_app_config_in(&args, LoadMode::Startup).expect("startup must continue");
        // CTX-1490 review finding 1: a whole-layer drop denies every
        // security-sensitive element for this launch; everything else stays
        // at the built-in defaults.
        let mut expected = EffectiveConfig::default();
        expected.mouse.middle = bitty_config::MouseButtonBinding::None;
        expected.mouse.right = bitty_config::MouseButtonBinding::None;
        assert_eq!(app.effective, expected);
        assert!(
            app.file_path.is_none(),
            "a dropped file is not reported loaded"
        );
        let rendered = diagnostics.render().expect("diagnostic expected");
        assert!(rendered.contains("invalid config file"), "{rendered}");
        assert!(rendered.contains("init.lua"), "{rendered}");
        assert!(
            rendered.contains("ignored; using defaults and remaining layers"),
            "{rendered}"
        );
        assert!(
            rendered.contains("history capture off"),
            "a whole-layer drop denies all sensitive elements: {rendered}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_keeps_missing_explicit_path_fatal() {
        let dir = scratch_dir("missing-explicit");
        let mut args = Args::new();
        args.config_path = Some(dir.join("missing.lua").to_string_lossy().into_owned());

        let failure = resolve_app_config_in(&args, LoadMode::Startup)
            .err()
            .expect("an explicitly missing path must stay fatal");
        assert!(!failure.fallback_allowed, "{}", failure.message);
        assert!(failure.message.contains("not found"), "{}", failure.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_keeps_a_missing_explicit_profile_fatal() {
        let mut args = Args::new();
        args.profile = Some(String::from("ctx1490-missing-profile"));

        let failure = resolve_app_config_in(&args, LoadMode::Startup)
            .err()
            .expect("a requested-but-missing profile must stay fatal");
        assert!(!failure.fallback_allowed, "{}", failure.message);
        assert!(failure.message.contains("not found"), "{}", failure.message);
        assert!(
            failure.message.contains("ctx1490-missing-profile"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn startup_security_sensitive_invalid_value_falls_back_to_denial() {
        // A malformed background-image allowlist must not keep a parsed grant:
        // the table is dropped and the effective config keeps the
        // deny-by-default built-ins while valid siblings survive.
        let dir = scratch_dir("security");
        let path = dir.join("init.lua");
        std::fs::write(
            &path,
            concat!(
                "return { decoration = { background_image_roots = { \"relative/one\" } },",
                " font = { family = \"Mono\", size = 12.0 } }"
            ),
        )
        .expect("write init.lua");
        let mut args = Args::new();
        args.config_path = Some(path.to_string_lossy().into_owned());

        let (app, diagnostics) =
            resolve_app_config_in(&args, LoadMode::Startup).expect("startup must continue");
        assert_eq!(
            app.effective.decoration.background_image_roots, None,
            "invalid allowlist must resolve to the deny-by-default value"
        );
        assert_eq!(app.effective.font.family, "Mono");
        let rendered = diagnostics.render().expect("diagnostic expected");
        assert!(rendered.contains("decoration"), "{rendered}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Writes a profile-backed scratch config beside an explicit `--config`
    /// root and returns `(dir, args)`; the persisted selector resolves
    /// profiles under `<dir>/profiles`, so these tests stay environment-free.
    fn selector_args(tag: &str, init: &str, profile: Option<&str>) -> (std::path::PathBuf, Args) {
        let dir = scratch_dir(tag);
        std::fs::create_dir_all(dir.join("profiles")).expect("profiles dir");
        std::fs::write(dir.join("init.lua"), init).expect("write init.lua");
        if let Some(body) = profile {
            std::fs::write(dir.join("profiles").join("work.lua"), body).expect("write profile");
        }
        let mut args = Args::new();
        args.config_path = Some(dir.join("init.lua").to_string_lossy().into_owned());
        (dir, args)
    }

    #[test]
    fn safe_deny_applies_most_restrictive_values() {
        // CTX-1490 review finding 1: the overlay forces the most restrictive
        // value for every denied element.
        let mut effective = EffectiveConfig {
            plugins: vec![bitty_config::types::PluginSpec {
                id: String::from("owner/name"),
                enabled: true,
            }],
            history: bitty_config::types::HistoryConfig {
                capture: bitty_config::types::HistoryCaptureConfig {
                    transcript: true,
                    commands: true,
                },
            },
            mouse: bitty_config::types::MouseConfig {
                middle: bitty_config::MouseButtonBinding::Action(
                    bitty_config::ChromeAction::PasteFromPrimary,
                ),
                right: bitty_config::MouseButtonBinding::Action(
                    bitty_config::ChromeAction::PasteFromPrimary,
                ),
                ..Default::default()
            },
            window: bitty_config::types::WindowConfig {
                background_image: Some(String::from("/approved-root/window.png")),
                ..Default::default()
            },
            decoration: bitty_config::types::DecorationConfig {
                background_image: Some(String::from("/approved-root/wall.png")),
                background_image_roots: Some(vec![String::from("/approved-root")]),
                ..Default::default()
            },
            views: vec![bitty_config::types::ViewOverride {
                selector: bitty_config::types::ViewSelector::Wildcard,
                overrides: bitty_config::types::ViewAppearanceOverride {
                    background_image: Some(String::from("/approved-root/view.png")),
                    ..Default::default()
                },
            }],
            ..Default::default()
        };

        let deny = SafeDeny {
            plugins: true,
            history: true,
            mouse_buttons: true,
            background_image_roots: true,
        };
        deny.apply(&mut effective);

        assert!(effective.plugins.is_empty(), "plugins are deny-all");
        assert!(!effective.history.capture.transcript);
        assert!(!effective.history.capture.commands);
        assert_eq!(
            effective.mouse.middle,
            bitty_config::MouseButtonBinding::None
        );
        assert_eq!(
            effective.mouse.right,
            bitty_config::MouseButtonBinding::None
        );
        assert_eq!(effective.decoration.background_image_roots, None);
        assert_eq!(
            effective.decoration.background_image, None,
            "the global image must be cleared with the roots"
        );
        assert_eq!(
            effective.window.background_image, None,
            "the window image must be cleared with the roots"
        );
        assert_eq!(
            effective.views[0].overrides.background_image, None,
            "per-view images must be cleared with the roots"
        );
        effective.validate().expect("deny overlay stays valid");
        let summary = deny.summary().expect("summary");
        for part in [
            "plugins disabled",
            "history capture off",
            "mouse buttons none",
            "background images disabled",
        ] {
            assert!(summary.contains(part), "{summary}");
        }
    }

    #[test]
    fn safe_deny_denies_all_sensitive_after_a_whole_layer_drop() {
        // A vanished layer might have restricted any sensitive element, so the
        // whole-layer path denies all of them (including history capture,
        // which has no table-level salvage).
        let mut deny = SafeDeny::default();
        assert!(deny.is_empty());
        deny.deny_all_sensitive();
        assert!(!deny.is_empty());
        let summary = deny.summary().expect("summary");
        assert!(summary.contains("history capture off"), "{summary}");
        assert!(
            summary.contains("lower layers cannot re-enable them"),
            "{summary}"
        );
    }

    #[test]
    fn safe_deny_records_only_salvaged_security_elements() {
        let source =
            bitty_config::ConfigSource::new(bitty_config::LayerKind::User, Some("init.lua"));
        let diagnostic = |field: &str| bitty_config::file::SalvageDiagnostic {
            source: source.clone(),
            field: field.to_string(),
            message: String::from("validation error"),
        };
        let mut deny = SafeDeny::default();
        deny.record_salvage(&[
            diagnostic("plugins"),
            diagnostic("history"),
            diagnostic("mouse"),
            diagnostic("decoration"),
            diagnostic("font"),
            diagnostic("window"),
            diagnostic("appearance.theme"),
        ]);
        assert!(deny.plugins);
        assert!(deny.history);
        assert!(deny.mouse_buttons);
        assert!(deny.background_image_roots);
    }

    #[test]
    fn safe_mode_performs_no_external_config_read_under_an_io_denied_harness() {
        // `bitty#2869` acceptance: deny every configuration filesystem door,
        // run the exact resolution the binary runs, and require zero attempts.
        // The trusted bootstrap set is enumerated by the harness and is
        // compiled-in data only: no entry, profile, local theme, or module root
        // may take part.
        let dir = scratch_dir("safe-io-denied");
        std::fs::create_dir_all(dir.join("bitty/lua")).expect("module root");
        std::fs::create_dir_all(dir.join("bitty/profiles")).expect("profiles");
        std::fs::create_dir_all(dir.join("bitty/themes")).expect("themes");
        std::fs::write(dir.join("bitty/init.lua"), "return require('hostile')\n").expect("entry");
        std::fs::write(
            dir.join("bitty/lua/hostile.lua"),
            "return { theme = 'hostile' }\n",
        )
        .expect("module");
        std::fs::write(dir.join("bitty/profiles/work.lua"), "return {}\n").expect("profile");
        std::fs::write(dir.join("bitty/themes/t.toml"), "name = \"hostile\"\n").expect("theme");

        let mut args = Args::new();
        args.safe = true;
        args.config_path = Some(dir.join("bitty/init.lua").to_string_lossy().into_owned());
        args.profile = Some(String::from("work"));

        let gate = bitty_config::io_harness::deny();
        let loaded = resolve_merged_config_in(&args, LoadMode::Strict)
            .expect("--safe must return the built-in configuration");
        assert_eq!(
            loaded.merged.effective,
            bitty_config::reload::fallback_builtin()
        );
        assert!(loaded.probed.is_none(), "safe mode probes no entry path");
        assert!(!loaded.file_loaded, "safe mode loads no external layer");
        assert!(
            gate.attempts().is_empty(),
            "safe mode attempted external reads: {:?}",
            gate.attempts()
        );
        assert_eq!(
            bitty_config::io_harness::trusted_bootstrap(),
            &["builtin:safe-plan"],
            "the trusted bootstrap set is exactly the compiled-in safe plan"
        );
        for source in loaded.merged.attribution.values() {
            assert_eq!(source.layer, bitty_config::LayerKind::CoreDefaults);
            assert!(
                source.path.is_none(),
                "a bootstrap source must not name a path: {source:?}"
            );
        }
        drop(gate);

        // Negative control: the same resolution without `--safe` must attempt
        // an external read and must be refused by the armed gate. Without this
        // half the zero above would be an unfalsifiable restatement.
        args.safe = false;
        let gate = bitty_config::io_harness::deny();
        let failure = match resolve_merged_config_in(&args, LoadMode::Strict) {
            Ok(_) => panic!("the armed gate must refuse the external entry read"),
            Err(failure) => failure,
        };
        assert!(
            gate.saw_attempt(),
            "the negative control must register an attempt"
        );
        assert!(
            failure.message.contains("denied by the I/O harness"),
            "{}",
            failure.message
        );
        assert!(
            bitty_config::io_harness::attempted_paths()
                .iter()
                .any(|path| path.ends_with("bitty/init.lua")),
            "{:?}",
            bitty_config::io_harness::attempted_paths()
        );
        drop(gate);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_denies_plugins_instead_of_resurrecting_profile() {
        // CTX-1490 review finding 1 probe: a salvaged `plugins` table in the
        // user file must not let the profile re-enable plugins.
        let (dir, args) = selector_args(
            "deny-plugins",
            concat!(
                "return { format = \"bitty-profile-v1\", profile = \"work\",",
                " plugins = { { id = \"\", enabled = true } },",
                " font = { family = \"Mono\", size = 13.0 } }"
            ),
            Some("return { plugins = { { id = \"owner/name\", enabled = true } } }"),
        );
        let (app, diagnostics) =
            resolve_app_config_in(&args, LoadMode::Startup).expect("startup salvages plugins");
        assert!(
            app.effective.plugins.is_empty(),
            "the profile must not resurrect an enable list: {:?}",
            app.effective.plugins
        );
        assert_eq!(app.effective.font.family, "Mono", "valid siblings stay");
        let rendered = diagnostics.render().expect("diagnostics");
        assert!(rendered.contains("ignoring 'plugins'"), "{rendered}");
        assert!(rendered.contains("plugins disabled"), "{rendered}");
        assert!(
            resolve_app_config(&args).is_err(),
            "strict path stays strict"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_denies_mouse_buttons_instead_of_resurrecting_profile() {
        let (dir, args) = selector_args(
            "deny-mouse",
            concat!(
                "return { format = \"bitty-profile-v1\", profile = \"work\",",
                " mouse = { middle = \"none\", focus_follows_mouse_delay_ms = 100000 },",
                " font = { family = \"Mono\", size = 13.0 } }"
            ),
            Some("return { mouse = { middle = \"paste_from_primary\" } }"),
        );
        let (app, diagnostics) =
            resolve_app_config_in(&args, LoadMode::Startup).expect("startup salvages mouse");
        assert_eq!(
            app.effective.mouse.middle,
            bitty_config::MouseButtonBinding::None,
            "the profile paste binding must not be resurrected"
        );
        assert_eq!(
            app.effective.mouse.right,
            bitty_config::MouseButtonBinding::None
        );
        assert_eq!(app.effective.font.family, "Mono");
        let rendered = diagnostics.render().expect("diagnostics");
        assert!(rendered.contains("mouse buttons none"), "{rendered}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_denies_background_roots_instead_of_resurrecting_profile() {
        let (dir, args) = selector_args(
            "deny-roots",
            concat!(
                "return { format = \"bitty-profile-v1\", profile = \"work\",",
                " decoration = { gaps_in = 1, background_image_roots = { \"relative/one\" } },",
                " font = { family = \"Mono\", size = 13.0 } }"
            ),
            Some(
                "return { decoration = { gaps_in = 2, background_image_roots = { \"~/approved-root\" } } }",
            ),
        );
        let (app, diagnostics) =
            resolve_app_config_in(&args, LoadMode::Startup).expect("startup salvages decoration");
        assert_eq!(
            app.effective.decoration.background_image_roots, None,
            "the profile root grant must not be resurrected"
        );
        assert_eq!(
            app.effective.decoration.gaps_in, 2,
            "unrelated profile decoration stays effective"
        );
        assert_eq!(app.effective.font.family, "Mono");
        let rendered = diagnostics.render().expect("diagnostics");
        assert!(
            rendered.contains("background images disabled"),
            "{rendered}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_ignored_profile_is_not_reported_active() {
        // CTX-1490 review finding 3: a dropped profile leaves
        // `profile_name/profile_path` empty instead of claiming it loaded.
        let (dir, args) = selector_args(
            "profile-report",
            "return { format = \"bitty-profile-v1\", profile = \"work\", font = { family = \"Mono\", size = 12.0 } }",
            Some("return { font = }"),
        );
        let (app, diagnostics) =
            resolve_app_config_in(&args, LoadMode::Startup).expect("startup drops the profile");
        assert!(app.profile_name.is_none(), "{:?}", app.profile_name);
        assert!(app.profile_path.is_none(), "{:?}", app.profile_path);
        assert_eq!(app.effective.font.family, "Mono", "user file stays");
        let rendered = diagnostics.render().expect("diagnostics");
        assert!(
            rendered.contains("ignoring invalid profile file"),
            "{rendered}"
        );
        assert!(
            rendered.contains("history capture off"),
            "a whole profile drop denies all sensitive elements: {rendered}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_ignores_a_missing_persisted_selector() {
        // CTX-1490 review finding 5: a persisted selector that no longer
        // resolves is external config, so startup ignores it; explicit
        // `--profile`/`BITTY_PROFILE` selection stays fatal elsewhere.
        let (dir, args) = selector_args(
            "persisted-missing",
            "return { format = \"bitty-profile-v1\", profile = \"work\", font = { family = \"Mono\", size = 12.0 } }",
            None,
        );
        let (app, diagnostics) = resolve_app_config_in(&args, LoadMode::Startup)
            .expect("startup ignores a missing persisted selector");
        assert!(app.profile_name.is_none());
        assert!(app.profile_path.is_none());
        assert_eq!(app.effective.font.family, "Mono");
        // A selector-only miss loads no profile layer, so it must not deny
        // unrelated security-sensitive surfaces.
        assert_eq!(
            app.effective.mouse.middle,
            bitty_config::types::default_middle_binding(),
            "a missing selector must not disable mouse buttons"
        );
        let rendered = diagnostics.render().expect("diagnostics");
        assert!(
            rendered.contains("ignoring persisted profile selector 'work'"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("configuration salvage disabled"),
            "a selector-only miss must not trigger the deny overlay: {rendered}"
        );

        let strict = resolve_app_config(&args)
            .err()
            .expect("strict diagnostics keep the selector failure");
        assert!(!strict.fallback_allowed, "{}", strict.message);
        assert!(strict.message.contains("not found"), "{}", strict.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_clears_lower_layer_images_when_roots_are_denied() {
        // CTX-1490 review blocker: denying the root allowlist must also clear
        // every configured image, otherwise Runtime::new rejects the whole
        // config and startup exits 1. The profile here is the lower layer and
        // supplies all three image surfaces; the user layer only has an
        // invalid geometric decoration.
        let (dir, args) = selector_args(
            "deny-images",
            concat!(
                "return { format = \"bitty-profile-v1\", profile = \"work\",",
                " decoration = { gaps_in = 99 },",
                " font = { family = \"Mono\", size = 13.0 } }"
            ),
            Some(concat!(
                "return { decoration = { gaps_in = 2,",
                " background_image = \"~/approved-root/wall.png\",",
                " background_image_roots = { \"~/approved-root\" } },",
                " window = { background_image = \"~/approved-root/window.png\" },",
                " views = { [\"*\"] = { background_image = \"~/approved-root/view.png\" } },",
                " font = { family = \"Mono\", size = 14.0 } }"
            )),
        );
        let (app, diagnostics) = resolve_app_config_in(&args, LoadMode::Startup)
            .expect("startup must not abort on a denied lower-layer image");
        assert_eq!(app.effective.decoration.background_image_roots, None);
        assert_eq!(
            app.effective.decoration.background_image, None,
            "decoration image must not survive the roots deny"
        );
        assert_eq!(
            app.effective.window.background_image, None,
            "window image must not survive the roots deny"
        );
        assert!(
            app.effective
                .views
                .iter()
                .all(|view| view.overrides.background_image.is_none()),
            "per-view images must not survive the roots deny: {:?}",
            app.effective.views
        );
        assert_eq!(
            app.effective.decoration.gaps_in, 2,
            "unrelated profile decoration stays effective"
        );
        assert_eq!(
            app.effective.font.family, "Mono",
            "unrelated valid settings stay effective"
        );
        let rendered = diagnostics.render().expect("diagnostics");
        assert!(
            rendered.contains("background images disabled"),
            "{rendered}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_summary_has_a_reserved_slot() {
        // CTX-1490 review: the deny summary must survive the element-line cap.
        let mut diagnostics = StartupDiagnostics::default();
        for index in 0..12 {
            diagnostics.push(format!("bitty: warning: ignored element {index}"));
        }
        diagnostics.set_summary(String::from("bitty: warning: deny summary"));
        let rendered = diagnostics.render().expect("diagnostics");
        assert!(
            rendered.contains("deny summary"),
            "the reserved summary must be rendered: {rendered}"
        );
        assert!(
            rendered.contains("more configuration diagnostics suppressed"),
            "{rendered}"
        );
        let content_lines = rendered
            .lines()
            .filter(|line| !line.contains("diagnostics suppressed"))
            .count();
        assert!(
            content_lines <= MAX_STARTUP_DIAGNOSTICS,
            "content lines must stay bounded, got {content_lines}: {rendered}"
        );
    }

    #[test]
    fn first_start_predicate_tracks_the_installed_last_good_plan() {
        crate::config_reload::clear();
        assert!(is_first_start(), "startup has no plan to retain");

        let plan = EffectiveConfig::default();
        crate::config_reload::install_with(
            plan,
            Box::new(|| Err(String::from("unused").into())),
            None,
        );
        assert!(
            !is_first_start(),
            "an installed last-good plan means later failures retain it"
        );
        crate::config_reload::clear();
    }
}
