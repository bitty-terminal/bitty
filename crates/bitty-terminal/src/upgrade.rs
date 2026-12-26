//! `bitty upgrade`: install-source detection and self-update (bitty#2925).
//!
//! Local-class subcommand per the accepted CLI contract: it needs no running
//! instance, never loads a plugin VM, and works under `--safe` for the
//! read-only paths. It removes the re-run-the-`curl`-pipeline step for
//! script-installed users without ever fighting a package manager and without
//! ever elevating.
//!
//! # Channels
//!
//! Detection is read-only and ordered (first match wins):
//!
//! | Channel | Evidence | Scope | Action |
//! | --- | --- | --- | --- |
//! | `script` | install marker `channel = "script"` whose `bin_dir` holds the running binary | user | download, verify, atomic replace, keep `bitty.prev` (`bitty.exe.prev` + `bitty.com.prev` on Windows) |
//! | `appimage` | `$APPIMAGE` names the running executable | user | same, replacing the AppImage file |
//! | `homebrew` | running binary under `$(HOMEBREW_CELLAR)/bitty` and `brew` on `PATH` | user | `brew upgrade bitty` with `--yes` |
//! | `scoop` | running binary under `$SCOOP/apps/bitty` and `scoop` on `PATH` | user | `scoop update bitty` with `--yes` |
//! | `aur` | `pacman -Qo` owns the binary but `pacman -Si` cannot find the package | user | `yay`/`paru -S --noconfirm bitty` with `--yes` |
//! | `nix` | running binary under the Nix store | system | print `nix profile upgrade bitty`, exit `7` |
//! | `apt` | `dpkg-query -S` owns the binary | system | print `apt-get ... --only-upgrade bitty`, exit `7` |
//! | `dnf` / `rpm` | `rpm -qf` owns the binary (`dnf` present or not) | system | print the upgrade command, exit `7` |
//! | `pacman` | `pacman -Qo` owns the binary and `pacman -Si` finds the package | system | print `pacman -Syu bitty`, exit `7` |
//! | `unknown` | none of the above | — | print manual commands and the docs link, exit `1` |
//!
//! On Windows, `script` installs upgrade both `bitty.exe` and its console
//! companion `bitty.com` in place using same-directory NTFS rename-aside
//! (`bitty.exe.prev` / `bitty.com.prev`), retiring any still-running older
//! binary to `.bitty-retired.<pid>.<seq>.old` and sweeping unlocked retired
//! files on later runs.
//!
//! # Exit codes (stable taxonomy)
//!
//! - `0` success (including "already current" and a printed plan/command).
//! - `1` `--check` found an update, or a fetch/verify/replace failure, or an
//!   undetectable install source.
//! - `2` usage error (contradictory flags, stray positional).
//! - `7` permission class: system-owned install, safe-mode write refusal, or
//!   a symlinked install target.
//!
//! # Bounds and safety
//!
//! Every fetch runs through the system `curl` with a fixed argv (no shell, no
//! interpolation): `--proto =https` (only a loopback test base may be plain
//! HTTP), `--proto-redir =https` (a redirect to a non-HTTPS URL is refused),
//! `--connect-timeout`, `--max-time`, `--max-redirs`, and `--max-filesize`.
//! The response is bounded again after the fact before any byte is parsed.
//! A download is verified against the release `SHA256SUMS` before the replace,
//! staged in the install directory itself, and swapped with `rename(2)` so the
//! previous binary survives as `bitty.prev`. Secret-shaped environment
//! variables never reach the child. No `unsafe`, no elevation, and no install
//! write outside the detected install directory (fetch staging goes to the
//! system temp directory and is removed on every path).
//!
//! # Trust model
//!
//! Verification is hash-only: `SHA256SUMS` is fetched from the same origin as
//! the asset, so it protects against a truncated or corrupted transfer, not
//! against a compromised CDN. A signed manifest is the follow-up; until it
//! lands the documented trust anchor is TLS plus the release workflow's own
//! `sha256sum -c` gate. `--dry-run` never downloads.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};

use crate::cli::Args;
use crate::doctor::json_escape;
use crate::version::version_semver;

// ---------------------------------------------------------------------------
// Exit codes (stable taxonomy, cli-contract-rfc.md)
// ---------------------------------------------------------------------------

/// Success: the requested action completed, or nothing had to change.
pub const EXIT_OK: i32 = 0;
/// `--check` found a newer published release (mirrors `diff`'s contract).
pub const EXIT_UPDATE_AVAILABLE: i32 = 1;
/// Generic failure: fetch, verification, replace, or an unknown channel.
pub const EXIT_GENERIC: i32 = 1;
/// CLI usage error (contradictory flags, stray positional).
pub const EXIT_USAGE: i32 = 2;
/// Permission class: system-owned install, safe-mode refusal, or symlinked
/// install target.
pub const EXIT_PERM: i32 = 7;

// ---------------------------------------------------------------------------
// Bounds and stable locations
// ---------------------------------------------------------------------------

/// Default release host (mirrored from GitHub Releases).
pub const CDN_DEFAULT: &str = "https://cdn.bitty.run";

/// Mutable stable pointer holding `vX.Y.Z` (published by the release job).
pub const LATEST_POINTER_SUFFIX: &str = "install/latest.txt";

/// Per-channel upgrade documentation printed by the unknown-channel refusal.
pub const UPGRADE_DOCS_URL: &str =
    "https://github.com/bitty-terminal/bitty/blob/main/packaging/upgrade.md";

/// Connect timeout for every `curl` fetch (`--connect-timeout`).
pub const CONNECT_TIMEOUT_SECS: u64 = 15;
/// Total transfer timeout for every `curl` fetch (`--max-time`).
pub const MAX_TIME_SECS: u64 = 180;
/// Redirect hops allowed for a fetch (`--max-redirs`).
pub const MAX_REDIRECTS: u64 = 3;
/// Byte bound for the `latest.txt` pointer.
pub const LATEST_POINTER_MAX_BYTES: u64 = 4096;
/// Byte bound for `SHA256SUMS`.
pub const SHA256SUMS_MAX_BYTES: u64 = 1 << 20;
/// Byte bound for one release asset (binaries are ~40 MiB; 256 MiB is slack).
pub const ASSET_MAX_BYTES: u64 = 256 << 20;
/// Byte bound for the install marker (it is a tiny flat object).
pub const MARKER_MAX_BYTES: u64 = 64 << 10;
/// Timeout for one local `--version` probe (backup verification).
pub const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for one package-manager ownership query.
pub const OWNER_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// Install-marker schema version written by `install.sh` / `install.ps1`.
pub const MARKER_SCHEMA: u32 = 1;

// ---------------------------------------------------------------------------
// Failure
// ---------------------------------------------------------------------------

/// One actionable failure: a stable exit code plus a one-line message.
#[derive(Debug)]
struct Failure {
    code: i32,
    message: String,
}

impl Failure {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        Self::new(EXIT_USAGE, message)
    }
}

/// Exit code of a completed action.
type Outcome = Result<i32, Failure>;

/// Maps an I/O error to a generic failure naming the operation's path.
fn io_failure(context: &str, error: &std::io::Error) -> Failure {
    Failure::new(EXIT_GENERIC, format!("{context}: {error}"))
}

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

/// A stable `major.minor.patch` release version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Semver {
    /// Parses `X.Y.Z` or `vX.Y.Z`; prereleases and suffixes are rejected
    /// (the stable channels never serve them).
    fn parse(raw: &str) -> Option<Self> {
        let bare = raw.trim();
        let bare = bare.strip_prefix('v').unwrap_or(bare);
        if bare.is_empty() || bare.contains('-') || bare.contains('+') {
            return None;
        }
        let mut parts = bare.split('.');
        let major = parse_version_part(parts.next()?)?;
        let minor = parse_version_part(parts.next()?)?;
        let patch = parse_version_part(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }

    /// Parses a release tag (`vX.Y.Z`) as published in `latest.txt`.
    fn parse_tag(raw: &str) -> Option<Self> {
        raw.strip_prefix('v')?;
        Self::parse(raw)
    }
}

/// One all-digit version part; empty or overflowing parts fail closed.
fn parse_version_part(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok()
}

impl std::fmt::Display for Semver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The running build's bare semver (`CARGO_PKG_VERSION`).
fn running_semver() -> Result<Semver, Failure> {
    Semver::parse(version_semver()).ok_or_else(|| {
        Failure::new(
            EXIT_GENERIC,
            format!(
                "this build reports version {:?}, which is not a stable X.Y.Z release; upgrade is unavailable",
                version_semver()
            ),
        )
    })
}

// ---------------------------------------------------------------------------
// Channels
// ---------------------------------------------------------------------------

/// Detected install source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// `install.sh` / `install.ps1` install recorded by the install marker.
    Script,
    /// AppImage invoked through `$APPIMAGE`.
    AppImage,
    /// Homebrew (user-scoped).
    Homebrew,
    /// Scoop (user-scoped, Windows).
    Scoop,
    /// AUR package built locally (user-scoped helper).
    Aur,
    /// Arch repository package (system-owned).
    Pacman,
    /// Debian/Ubuntu package (system-owned).
    Apt,
    /// Fedora/RHEL package with `dnf` (system-owned).
    Dnf,
    /// rpm-managed install without `dnf` (system-owned).
    Rpm,
    /// Nix store path (system-owned).
    Nix,
    /// Undetectable.
    Unknown,
}

impl Channel {
    /// Stable token used in output and tests.
    fn token(self) -> &'static str {
        match self {
            Self::Script => "script",
            Self::AppImage => "appimage",
            Self::Homebrew => "homebrew",
            Self::Scoop => "scoop",
            Self::Aur => "aur",
            Self::Pacman => "pacman",
            Self::Apt => "apt",
            Self::Dnf => "dnf",
            Self::Rpm => "rpm",
            Self::Nix => "nix",
            Self::Unknown => "unknown",
        }
    }

    /// Self-managed channels that `bitty upgrade` can replace in place.
    fn is_self_managed(self) -> bool {
        matches!(self, Self::Script | Self::AppImage)
    }

    /// Channels owned by the system package manager: never executed.
    fn is_system_owned(self) -> bool {
        matches!(
            self,
            Self::Pacman | Self::Apt | Self::Dnf | Self::Rpm | Self::Nix
        )
    }

    /// Delegated command printed for the channel (never contains a secret).
    fn delegated_command(self, helper: Option<&str>) -> Option<String> {
        match self {
            Self::Homebrew => Some("brew upgrade bitty".to_string()),
            Self::Scoop => Some("scoop update bitty".to_string()),
            Self::Aur => Some(match helper {
                Some(helper) => format!("{helper} -S --noconfirm bitty"),
                None => "yay -S --noconfirm bitty".to_string(),
            }),
            Self::Pacman => Some("sudo pacman -Syu bitty".to_string()),
            Self::Apt => {
                Some("sudo apt-get update && sudo apt-get install --only-upgrade bitty".to_string())
            }
            Self::Dnf => Some("sudo dnf upgrade bitty".to_string()),
            Self::Rpm => Some("sudo rpm -U bitty-<version>-1.<arch>.rpm".to_string()),
            Self::Nix => Some("nix profile upgrade bitty".to_string()),
            Self::Script | Self::AppImage | Self::Unknown => None,
        }
    }

    /// Fixed argv for the user-scoped delegated channels (`--yes` only).
    ///
    /// On Windows, when `scoop` resolves to a concrete shim path (e.g.
    /// `scoop.cmd`), pass it directly as `argv[0]` rather than wrapping it in
    /// `%COMSPEC%` / `cmd.exe`, so Rust's `std::process::Command` applies its
    /// batch-file escaping (`make_bat_command_line`) and resolves `cmd.exe`
    /// from the system directory.
    fn delegated_argv(
        self,
        helper: Option<&str>,
        tool_path: Option<&Path>,
    ) -> Option<Vec<OsString>> {
        match self {
            Self::Homebrew => Some(vec!["brew".into(), "upgrade".into(), "bitty".into()]),
            Self::Scoop => {
                let program = tool_path.map_or_else(
                    || OsString::from("scoop"),
                    |path| path.as_os_str().to_os_string(),
                );
                Some(vec![program, "update".into(), "bitty".into()])
            }
            Self::Aur => Some(vec![
                OsString::from(helper.unwrap_or("yay")),
                "-S".into(),
                "--noconfirm".into(),
                "bitty".into(),
            ]),
            _ => None,
        }
    }
}

/// Where the running binary lives (self-managed channels only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// Running binary (or AppImage) path.
    binary: PathBuf,
    /// Directory that contains it (the only directory upgrade writes to).
    bin_dir: PathBuf,
}

impl Location {
    /// Derives the location from the binary path.
    fn for_binary(binary: PathBuf) -> Self {
        let bin_dir = binary
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        Self { binary, bin_dir }
    }
}

/// One detection result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detection {
    channel: Channel,
    /// Human evidence naming the marker/env/query that matched.
    evidence: String,
    /// Self-managed install location (absent for delegated channels).
    location: Option<Location>,
    /// AUR helper found on `PATH` (`yay`/`paru`).
    helper: Option<String>,
}

// ---------------------------------------------------------------------------
// Probe (injectable environment)
// ---------------------------------------------------------------------------

/// Everything detection reads: the running executable, the `PATH` search
/// directories, and an environment lookup. Injectable so the detection table
/// is provable with stub tools and a fake `PATH` (no process-environment
/// mutation, no real package manager).
pub struct Probe<'a> {
    /// Running executable path (`current_exe` in production).
    pub exe: PathBuf,
    /// `PATH` directories, in order.
    pub path_dirs: Vec<PathBuf>,
    /// Environment lookup (`None` when unset or empty).
    pub env: &'a dyn Fn(&str) -> Option<String>,
}

impl Probe<'static> {
    /// Production probe: `current_exe`, `PATH`, and the process environment.
    fn from_process() -> Self {
        let path_dirs = std::env::var_os("PATH")
            .map(|value| std::env::split_paths(&value).collect())
            .unwrap_or_default();
        Self {
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("bitty")),
            path_dirs,
            env: &process_env,
        }
    }
}

impl Probe<'_> {
    fn env_value(&self, key: &str) -> Option<String> {
        (self.env)(key).filter(|value| !value.is_empty())
    }

    /// First executable named `tool` on the probe's `PATH`.
    fn which(&self, tool: &str) -> Option<PathBuf> {
        which_in(tool, &self.path_dirs, self.env_value("PATHEXT").as_deref())
    }
}

/// Process-environment lookup (the production [`Probe::env`]).
fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Default Windows `PATHEXT` list used when the variable is unset or empty.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Extensions directly spawnable by `std::process::Command::new` on Windows
/// (`.bat`/`.cmd` go through stdlib `make_bat_command_line` escaping since Rust
/// 1.77.2; interpreter-only scripts such as `.ps1`, `.vbs`, `.js`, and `.py`
/// cannot be spawned directly via `CreateProcessW`).
const WINDOWS_DIRECT_SPAWN_EXTS: &[&str] = &["com", "exe", "bat", "cmd"];

/// Returns `true` when `ext` (with or without a single leading `.`) is
/// directly spawnable by `std::process::Command::new` on Windows.
fn is_windows_direct_spawn_ext(ext: &str) -> bool {
    let bare = ext.strip_prefix('.').unwrap_or(ext);
    WINDOWS_DIRECT_SPAWN_EXTS
        .iter()
        .any(|allowed| bare.eq_ignore_ascii_case(allowed))
}

/// Parses a semicolon-separated `PATHEXT` value into candidate extensions.
fn parse_pathext(pathext: Option<&str>) -> Vec<String> {
    let raw = pathext
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_PATHEXT);
    let extensions: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|ext| !ext.trim_start_matches('.').is_empty())
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_string()
            } else {
                format!(".{ext}")
            }
        })
        .collect();
    if extensions.is_empty() {
        DEFAULT_PATHEXT.split(';').map(str::to_string).collect()
    } else {
        extensions
    }
}

/// Returns `true` when `tool` already ends with one of the `PATHEXT` entries
/// (case-insensitive).
fn has_pathext(tool: &str, extensions: &[String]) -> bool {
    let lower = tool.to_ascii_lowercase();
    extensions
        .iter()
        .any(|ext| lower.ends_with(&ext.to_ascii_lowercase()))
}

/// Candidate lookup in one directory using Windows `PATHEXT` semantics.
///
/// Appends each `PATHEXT` extension rather than replacing an existing one,
/// never selects an extensionless file when `PATHEXT` applies, and skips
/// interpreter-only script extensions that `Command::new` cannot spawn
/// directly. Also checks the ASCII-lowercased extension when the exact casing
/// misses so uppercase `PATHEXT` defaults match lowercase shims (e.g.
/// `scoop.cmd`) on case-sensitive filesystems during tests, and falls back to
/// `{tool}.exe` when `PATHEXT` omits `.EXE` (matching Windows `CreateProcessW`
/// / `SearchPathW`).
fn find_windows_candidate(dir: &Path, tool: &str, extensions: &[String]) -> Option<PathBuf> {
    if has_pathext(tool, extensions)
        && Path::new(tool)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(is_windows_direct_spawn_ext)
    {
        let candidate = dir.join(tool);
        if is_regular_file(&candidate) {
            return Some(candidate);
        }
    }
    for ext in extensions {
        if !is_windows_direct_spawn_ext(ext) {
            continue;
        }
        let candidate = dir.join(format!("{tool}{ext}"));
        if is_regular_file(&candidate) {
            return Some(candidate);
        }
        let lower_ext = ext.to_ascii_lowercase();
        if lower_ext != *ext {
            let lower_candidate = dir.join(format!("{tool}{lower_ext}"));
            if is_regular_file(&lower_candidate) {
                return Some(lower_candidate);
            }
        }
    }
    // Windows `CreateProcessW` / `SearchPathW` always try `.exe` even when
    // `%PATHEXT%` omits `.EXE`, without ever selecting an extensionless file.
    if !extensions.iter().any(|ext| {
        ext.strip_prefix('.')
            .unwrap_or(ext)
            .eq_ignore_ascii_case("exe")
    }) {
        let exe_candidate = dir.join(format!("{tool}.exe"));
        if is_regular_file(&exe_candidate) {
            return Some(exe_candidate);
        }
    }
    None
}

/// `PATH` search: first regular executable file named `tool`.
fn which_in(tool: &str, dirs: &[PathBuf], pathext: Option<&str>) -> Option<PathBuf> {
    which_in_platform(tool, dirs, pathext, cfg!(windows))
}

/// Platform-parameterized `PATH` search so Windows `PATHEXT` rules are
/// directly testable on every OS.
fn which_in_platform(
    tool: &str,
    dirs: &[PathBuf],
    pathext: Option<&str>,
    windows: bool,
) -> Option<PathBuf> {
    if windows {
        let extensions = parse_pathext(pathext);
        for dir in dirs {
            if let Some(found) = find_windows_candidate(dir, tool, &extensions) {
                return Some(found);
            }
        }
        return None;
    }
    for dir in dirs {
        let candidate = dir.join(tool);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// Detects the install source from read-only evidence.
fn detect(probe: &Probe<'_>) -> Detection {
    detect_script(probe)
        .or_else(|| detect_appimage(probe))
        .or_else(|| detect_homebrew(probe))
        .or_else(|| detect_scoop(probe))
        .or_else(|| detect_nix(probe))
        .or_else(|| detect_dpkg(probe))
        .or_else(|| detect_rpm(probe))
        .or_else(|| detect_pacman(probe))
        .unwrap_or_else(|| Detection {
            channel: Channel::Unknown,
            evidence: "no install marker, $APPIMAGE, or package-manager owner matched".to_string(),
            location: None,
            helper: None,
        })
}

/// Platform binary file name inside a bin directory.
fn binary_file_name() -> &'static str {
    if cfg!(windows) { "bitty.exe" } else { "bitty" }
}

/// `script` channel: the install marker names this binary's directory.
fn detect_script(probe: &Probe<'_>) -> Option<Detection> {
    let marker_path = marker_path(probe.env)?;
    let marker = Marker::read(&marker_path).ok()?;
    if marker.channel != "script" {
        return None;
    }
    let binary = PathBuf::from(&marker.bin_dir).join(binary_file_name());
    if !same_path(&binary, &probe.exe) {
        return None;
    }
    Some(Detection {
        channel: Channel::Script,
        evidence: format!("install marker {}", marker_path.display()),
        location: Some(Location::for_binary(binary)),
        helper: None,
    })
}

/// `appimage` channel: `$APPIMAGE` is the running file.
fn detect_appimage(probe: &Probe<'_>) -> Option<Detection> {
    let appimage = PathBuf::from(probe.env_value("APPIMAGE")?);
    if !same_path(&appimage, &probe.exe) {
        return None;
    }
    Some(Detection {
        channel: Channel::AppImage,
        evidence: "$APPIMAGE".to_string(),
        location: Some(Location::for_binary(appimage)),
        helper: None,
    })
}

/// Homebrew cellars to check, most specific first.
fn homebrew_cellars(probe: &Probe<'_>) -> Vec<PathBuf> {
    let mut cellars = Vec::new();
    if let Some(cellar) = probe.env_value("HOMEBREW_CELLAR") {
        cellars.push(PathBuf::from(cellar));
    }
    if let Some(prefix) = probe.env_value("HOMEBREW_PREFIX") {
        cellars.push(PathBuf::from(prefix).join("Cellar"));
    }
    // Conventional prefixes: the same OS layout the formula itself uses, not
    // a developer path.
    cellars.push(PathBuf::from("/opt/homebrew/Cellar"));
    cellars.push(PathBuf::from("/usr/local/Cellar"));
    cellars
}

/// `homebrew` channel: running binary lives in the Homebrew cellar.
fn detect_homebrew(probe: &Probe<'_>) -> Option<Detection> {
    probe.which("brew")?;
    let root = homebrew_cellars(probe)
        .into_iter()
        .map(|cellar| cellar.join("bitty"))
        .find(|root| path_starts_with(&probe.exe, root))?;
    Some(Detection {
        channel: Channel::Homebrew,
        evidence: format!("binary under {}", root.display()),
        location: None,
        helper: None,
    })
}

/// `scoop` channel: running binary lives in the Scoop app directory.
fn detect_scoop(probe: &Probe<'_>) -> Option<Detection> {
    probe.which("scoop")?;
    let mut roots = Vec::new();
    if let Some(root) = probe.env_value("SCOOP") {
        roots.push(PathBuf::from(root));
    }
    if let Some(profile) = probe.env_value("USERPROFILE") {
        roots.push(PathBuf::from(profile).join("scoop"));
    }
    let root = roots
        .into_iter()
        .map(|root| root.join("apps").join("bitty"))
        .find(|root| path_starts_with(&probe.exe, root))?;
    Some(Detection {
        channel: Channel::Scoop,
        evidence: format!("binary under {}", root.display()),
        location: None,
        helper: None,
    })
}

/// `nix` channel: the Nix store is an unambiguous install source.
fn detect_nix(probe: &Probe<'_>) -> Option<Detection> {
    let store = probe
        .env_value("NIX_STORE_DIR")
        .map_or_else(|| PathBuf::from("/nix/store"), PathBuf::from);
    if !path_starts_with(&probe.exe, &store) {
        return None;
    }
    Some(Detection {
        channel: Channel::Nix,
        evidence: format!("binary under {}", store.display()),
        location: None,
        helper: None,
    })
}

/// `apt` channel: `dpkg-query -S` owns the running binary.
fn detect_dpkg(probe: &Probe<'_>) -> Option<Detection> {
    let tool = probe.which("dpkg-query")?;
    let exe = probe.exe.to_string_lossy();
    let output = run_bounded(
        Command::new(&tool).args(["-S", exe.as_ref()]),
        OWNER_QUERY_TIMEOUT,
    )?;
    if !output.status.success() {
        return None;
    }
    Some(Detection {
        channel: Channel::Apt,
        evidence: "dpkg-query -S owns the binary".to_string(),
        location: None,
        helper: None,
    })
}

/// `rpm`-family channels: `rpm -qf` owns the binary; `dnf` decides the verb.
fn detect_rpm(probe: &Probe<'_>) -> Option<Detection> {
    let tool = probe.which("rpm")?;
    let exe = probe.exe.to_string_lossy();
    let output = run_bounded(
        Command::new(&tool).args(["-qf", exe.as_ref()]),
        OWNER_QUERY_TIMEOUT,
    )?;
    if !output.status.success() {
        return None;
    }
    let channel = if probe.which("dnf").is_some() {
        Channel::Dnf
    } else {
        Channel::Rpm
    };
    Some(Detection {
        channel,
        evidence: "rpm -qf owns the binary".to_string(),
        location: None,
        helper: None,
    })
}

/// `pacman` / `aur` channels: `pacman -Qo` owns the binary; `pacman -Si`
/// decides whether the package came from a configured repository.
fn detect_pacman(probe: &Probe<'_>) -> Option<Detection> {
    let tool = probe.which("pacman")?;
    let exe = probe.exe.to_string_lossy();
    let output = run_bounded(
        Command::new(&tool).args(["-Qo", exe.as_ref()]),
        OWNER_QUERY_TIMEOUT,
    )?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let package = package_from_pacman_query(&stdout)?;
    let in_repo = run_bounded(
        Command::new(&tool).args(["-Si", package.as_str()]),
        OWNER_QUERY_TIMEOUT,
    )
    .is_some_and(|probe| probe.status.success());
    if in_repo {
        return Some(Detection {
            channel: Channel::Pacman,
            evidence: format!(
                "pacman -Qo owns the binary ({package} is in a configured repository)"
            ),
            location: None,
            helper: None,
        });
    }
    let helper = ["yay", "paru"]
        .into_iter()
        .find(|candidate| probe.which(candidate).is_some())
        .map(str::to_string);
    Some(Detection {
        channel: Channel::Aur,
        evidence: format!(
            "pacman -Qo owns the binary ({package} is not in a configured repository)"
        ),
        location: None,
        helper,
    })
}

/// Parses `pacman -Qo` output (`/usr/bin/bitty is owned by bitty 0.0.27-1`).
fn package_from_pacman_query(stdout: &str) -> Option<String> {
    let (_, rest) = stdout.split_once(" is owned by ")?;
    rest.split_whitespace().next().map(str::to_string)
}

/// Component-prefix test (`path` is `root` or below it), lexical on purpose:
/// the Nix store, cellar, and Scoop roots are compared without touching disk.
fn path_starts_with(path: &Path, root: &Path) -> bool {
    let mut path_components = path.components();
    for root_component in root.components() {
        match path_components.next() {
            Some(component) if component == root_component => {}
            _ => return false,
        }
    }
    true
}

/// Whether two paths name the same file (canonical when both exist).
fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Install marker
// ---------------------------------------------------------------------------

/// Marker path: `%LOCALAPPDATA%\bitty\install.json` on Windows,
/// `$XDG_DATA_HOME/bitty/install.json` (`~/.local/share` fallback) elsewhere.
fn marker_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let base = if cfg!(windows) {
        PathBuf::from(env("LOCALAPPDATA")?)
    } else {
        match env("XDG_DATA_HOME") {
            Some(data_home) if Path::new(&data_home).is_absolute() => PathBuf::from(data_home),
            _ => PathBuf::from(env("HOME")?).join(".local").join("share"),
        }
    };
    Some(base.join("bitty").join("install.json"))
}

/// One install marker (written by `install.sh` / `install.ps1`, refreshed by
/// `bitty upgrade`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    /// `script` today; the field keeps the marker channel-agnostic.
    channel: String,
    /// Install prefix the script was given.
    prefix: String,
    /// Directory holding the installed binary.
    bin_dir: String,
    /// Installed version (bare `X.Y.Z`).
    version: String,
    /// SHA-256 of the installed binary.
    binary_sha256: String,
    /// UTC timestamp of the last successful install or upgrade.
    installed_at: String,
}

impl Marker {
    /// Reads and parses a marker; every problem is an evidence string.
    fn read(path: &Path) -> Result<Self, String> {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!("{}: not a regular file", path.display()));
        }
        if metadata.len() > MARKER_MAX_BYTES {
            return Err(format!(
                "{}: {} bytes exceeds the {MARKER_MAX_BYTES} byte marker bound",
                path.display(),
                metadata.len()
            ));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Self::parse(&text).ok_or_else(|| format!("{}: malformed marker", path.display()))
    }

    /// Strict parse of the flat marker object.
    fn parse(text: &str) -> Option<Self> {
        let fields = parse_flat_object(text)?;
        let mut schema = None;
        let mut channel = None;
        let mut prefix = None;
        let mut bin_dir = None;
        let mut version = None;
        let mut binary_sha256 = None;
        let mut installed_at = None;
        for (key, value) in fields {
            match (key.as_str(), value) {
                ("schema", FlatValue::Raw(raw)) => schema = Some(raw),
                ("schema", FlatValue::Str(_)) => return None,
                ("channel", FlatValue::Str(val)) => channel = Some(val),
                ("channel", FlatValue::Raw(_)) => return None,
                ("prefix", FlatValue::Str(val)) => prefix = Some(val),
                ("prefix", FlatValue::Raw(_)) => return None,
                ("bin_dir", FlatValue::Str(val)) => bin_dir = Some(val),
                ("bin_dir", FlatValue::Raw(_)) => return None,
                ("version", FlatValue::Str(val)) => version = Some(val),
                ("version", FlatValue::Raw(_)) => return None,
                ("binary_sha256", FlatValue::Str(val)) => binary_sha256 = Some(val),
                ("binary_sha256", FlatValue::Raw(_)) => return None,
                ("installed_at", FlatValue::Str(val)) => installed_at = Some(val),
                ("installed_at", FlatValue::Raw(_)) => return None,
                _ => {}
            }
        }
        if schema?.parse::<u32>().ok()? != MARKER_SCHEMA {
            return None;
        }
        let marker = Self {
            channel: channel?,
            prefix: prefix?,
            bin_dir: bin_dir?,
            version: version?,
            binary_sha256: binary_sha256?,
            installed_at: installed_at?,
        };
        if marker.bin_dir.is_empty() || marker.channel.is_empty() {
            return None;
        }
        Some(marker)
    }

    /// Serializes the marker (pretty, stable key order).
    fn to_json(&self) -> String {
        format!(
            "{{\n  \"schema\": {MARKER_SCHEMA},\n  \"channel\": \"{}\",\n  \"prefix\": \"{}\",\n  \"bin_dir\": \"{}\",\n  \"version\": \"{}\",\n  \"binary_sha256\": \"{}\",\n  \"installed_at\": \"{}\"\n}}\n",
            json_escape(&self.channel),
            json_escape(&self.prefix),
            json_escape(&self.bin_dir),
            json_escape(&self.version),
            json_escape(&self.binary_sha256),
            json_escape(&self.installed_at),
        )
    }

    /// Rewrites the marker after a successful upgrade/rollback.
    fn refresh(&mut self, version: &Semver, binary_sha256: &str) {
        self.version = version.to_string();
        self.binary_sha256 = binary_sha256.to_string();
        self.installed_at = iso8601_utc(SystemTime::now());
    }

    /// Writes the marker atomically (staged in the same directory).
    fn write(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);

        let Some(parent) = path.parent() else {
            return Err(std::io::Error::other("marker path has no parent"));
        };
        if let Ok(meta) = std::fs::symlink_metadata(parent) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "marker parent is a symlink or not a directory",
                ));
            }
        }
        std::fs::create_dir_all(parent)?;
        let parent_meta = std::fs::symlink_metadata(parent)?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "marker parent is a symlink or not a directory",
            ));
        }
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "refusing to overwrite a symlink or non-regular marker file",
                ));
            }
        }
        let staged = parent.join(format!(
            ".install.json.{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let write_res = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged)?;
            file.write_all(self.to_json().as_bytes())?;
            file.sync_all()
        })();
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&staged);
            return Err(err);
        }
        let result = std::fs::rename(&staged, path);
        if result.is_err() {
            let _ = std::fs::remove_file(&staged);
        }
        result
    }
}

/// Refreshes the marker after a self-managed upgrade when it describes this
/// install directory. Best effort: a failure only warns.
fn refresh_marker(env: &dyn Fn(&str) -> Option<String>, location: &Location, version: &Semver) {
    let Some(path) = marker_path(env) else {
        return;
    };
    let Ok(mut marker) = Marker::read(&path) else {
        return;
    };
    if !same_path(Path::new(&marker.bin_dir), &location.bin_dir) {
        return;
    }
    let Ok(digest) = sha256_file(&location.binary) else {
        return;
    };
    marker.refresh(version, &digest);
    if let Err(error) = marker.write(&path) {
        eprintln!(
            "bitty upgrade: warning: could not refresh {}: {error}",
            path.display()
        );
    }
}

/// Flat JSON scalar value (`"..."` string vs unquoted literal).
enum FlatValue {
    Str(String),
    Raw(String),
}

/// Strict parser for the flat JSON object the marker uses (string values,
/// `\uXXXX` escapes, no nesting). Returns `None` on any deviation.
fn parse_flat_object(text: &str) -> Option<Vec<(String, FlatValue)>> {
    let mut scanner = Scanner {
        bytes: text.as_bytes(),
        pos: 0,
    };
    scanner.skip_whitespace();
    scanner.expect(b'{')?;
    let mut fields = Vec::new();
    scanner.skip_whitespace();
    if scanner.peek() == Some(b'}') {
        scanner.bump();
    } else {
        loop {
            scanner.skip_whitespace();
            let key = scanner.string()?;
            scanner.skip_whitespace();
            scanner.expect(b':')?;
            scanner.skip_whitespace();
            let value = scanner.scalar()?;
            fields.push((key, value));
            scanner.skip_whitespace();
            match scanner.peek()? {
                b',' => {
                    scanner.bump();
                }
                b'}' => {
                    scanner.bump();
                    break;
                }
                _ => return None,
            }
        }
    }
    scanner.skip_whitespace();
    if scanner.pos != scanner.bytes.len() {
        return None;
    }
    Some(fields)
}

/// Byte scanner for [`parse_flat_object`].
struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Scanner<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) {
        self.pos += 1;
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.bump();
        }
    }

    fn expect(&mut self, byte: u8) -> Option<()> {
        if self.peek()? == byte {
            self.bump();
            Some(())
        } else {
            None
        }
    }

    fn string(&mut self) -> Option<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let byte = self.peek()?;
            self.bump();
            match byte {
                b'"' => return Some(out),
                b'\\' => {
                    let escape = self.peek()?;
                    self.bump();
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut code = 0u32;
                            for _ in 0..4 {
                                let digit = self.peek()?;
                                self.bump();
                                code = code * 16 + (digit as char).to_digit(16)?;
                            }
                            out.push(char::from_u32(code)?);
                        }
                        _ => return None,
                    }
                }
                byte if byte < 0x20 => return None,
                byte => {
                    // The input is a &str, so a multi-byte UTF-8 sequence is
                    // copied verbatim from the original text.
                    let start = self.pos - 1;
                    let width = utf8_width(byte)?;
                    if start + width > self.bytes.len() {
                        return None;
                    }
                    out.push_str(std::str::from_utf8(&self.bytes[start..start + width]).ok()?);
                    self.pos = start + width;
                }
            }
        }
    }

    /// String, number, boolean, or null: string fields require `FlatValue::Str`
    /// while `schema` requires `FlatValue::Raw`, keeping forward-compatible
    /// unknown fields harmless.
    fn scalar(&mut self) -> Option<FlatValue> {
        match self.peek()? {
            b'"' => self.string().map(FlatValue::Str),
            _ => {
                let start = self.pos;
                while let Some(byte) = self.peek() {
                    if matches!(byte, b',' | b'}' | b' ' | b'\t' | b'\n' | b'\r') {
                        break;
                    }
                    self.bump();
                }
                if self.pos == start {
                    return None;
                }
                std::str::from_utf8(&self.bytes[start..self.pos])
                    .ok()
                    .map(|raw| FlatValue::Raw(raw.to_string()))
            }
        }
    }
}

/// UTF-8 sequence width from its leading byte.
fn utf8_width(byte: u8) -> Option<usize> {
    match byte {
        0x00..=0x7f => Some(1),
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Timestamps
// ---------------------------------------------------------------------------

/// `YYYY-MM-DDTHH:MM:SSZ` for one system time (UTC, no external crate).
fn iso8601_utc(now: SystemTime) -> String {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let days = (seconds / 86_400) as i64;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        remainder / 3600,
        (remainder % 3600) / 60,
        remainder % 60
    )
}

/// Days since the Unix epoch to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = (shifted - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

// ---------------------------------------------------------------------------
// Hashing
// ---------------------------------------------------------------------------

/// Lowercase hex SHA-256 of one file.
fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for index in 0..digest.len() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{:02x}", digest[index]);
    }
    Ok(hex)
}

/// The digest `SHA256SUMS` records for exactly `asset` (`<hex>  <name>` or
/// `<hex> *<name>`). Ambiguous or malformed entries fail closed.
fn digest_for(sums: &str, asset: &str) -> Option<String> {
    let mut found = None;
    for line in sums.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split_whitespace();
        let digest = fields.next()?;
        let name = fields.next()?.trim_start_matches('*');
        if fields.next().is_some() {
            return None;
        }
        if name != asset {
            continue;
        }
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        if found.is_some() {
            return None;
        }
        found = Some(digest.to_ascii_lowercase());
    }
    found
}

// ---------------------------------------------------------------------------
// Network (bounded system curl)
// ---------------------------------------------------------------------------

/// Release base URL: `BITTY_CDN_BASE` override (test/manual) or the CDN.
fn cdn_base(probe: &Probe<'_>) -> Result<String, Failure> {
    let raw = probe
        .env_value("BITTY_CDN_BASE")
        .unwrap_or_else(|| CDN_DEFAULT.to_string());
    let base = raw.trim_end_matches('/').to_string();
    let scheme = base.split_once("://").map(|(scheme, _)| scheme);
    match scheme {
        Some("https") => Ok(base),
        Some("http") if is_loopback_url(&base) => Ok(base),
        _ => Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "BITTY_CDN_BASE={raw:?} is not an HTTPS URL (only a loopback test base may use HTTP)"
            ),
        )),
    }
}

/// Loopback check for the plain-HTTP test seam.
fn is_loopback_url(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

/// Fixed `curl` argv for one fetch.
///
/// `--proto =https` unless the URL is a loopback test base; `--proto-redir
/// =https` always, so a redirect to a non-HTTPS URL is refused. No CA, proxy,
/// or TLS override: the system store and the inherited proxy environment stay
/// authoritative. `--write-out` returns the HTTP status on stdout (the body
/// goes to `dest`), so HTTP failures stay typed without `--fail`.
fn curl_argv(url: &str, dest: &Path, max_bytes: u64) -> Result<Vec<String>, Failure> {
    let proto = if url.starts_with("https://") {
        "=https"
    } else if url.starts_with("http://") && is_loopback_url(url) {
        "=https,http"
    } else {
        return Err(Failure::new(
            EXIT_GENERIC,
            format!("refusing to fetch a non-HTTPS URL: {url}"),
        ));
    };
    Ok(vec![
        "--silent".to_string(),
        "--show-error".to_string(),
        "--location".to_string(),
        "--globoff".to_string(),
        "--max-redirs".to_string(),
        MAX_REDIRECTS.to_string(),
        "--proto".to_string(),
        proto.to_string(),
        "--proto-redir".to_string(),
        "=https".to_string(),
        "--connect-timeout".to_string(),
        CONNECT_TIMEOUT_SECS.to_string(),
        "--max-time".to_string(),
        MAX_TIME_SECS.to_string(),
        "--max-filesize".to_string(),
        max_bytes.to_string(),
        "--write-out".to_string(),
        "%{http_code}".to_string(),
        "--output".to_string(),
        dest.to_string_lossy().into_owned(),
        url.to_string(),
    ])
}

/// System `curl` executable name (`curl.exe` inbox binary on Windows).
fn curl_program() -> &'static str {
    if cfg!(windows) { "curl.exe" } else { "curl" }
}

/// Runs one bounded `curl` fetch; returns the HTTP status code.
fn run_curl(url: &str, dest: &Path, max_bytes: u64) -> Result<u16, Failure> {
    let argv = curl_argv(url, dest, max_bytes)?;
    let program = curl_program();
    let mut command = Command::new(program);
    command.args(&argv);
    scrub_secret_env(&mut command);
    let output = command.stdin(Stdio::null()).output().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Failure::new(
                EXIT_GENERIC,
                format!("`{program}` not found on PATH; install curl to use `bitty upgrade`"),
            )
        } else {
            Failure::new(EXIT_GENERIC, format!("cannot run `{program}`: {error}"))
        }
    })?;
    let status_code = output.status.code();
    let http_status = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u16>()
        .unwrap_or(0);
    if status_code != Some(0) {
        return Err(classify_curl_failure(&output, max_bytes));
    }
    Ok(http_status)
}

/// Typed refusal for a failed `curl` transfer (raw stderr is never echoed).
fn classify_curl_failure(output: &Output, max_bytes: u64) -> Failure {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = match output.status.code() {
        Some(63) => format!(
            "refused: the response exceeds the {max_bytes} byte bound (curl --max-filesize); nothing was written"
        ),
        Some(28) => "the release host did not answer within the transfer timeout".to_string(),
        Some(60) => "the release host's TLS certificate could not be verified".to_string(),
        Some(6) => "the release host could not be resolved".to_string(),
        Some(7) => "the release host refused the connection".to_string(),
        Some(23) => "cannot write the download to disk".to_string(),
        _ if stderr.contains("(in redirect)") => {
            "refused: the release host redirected to a non-HTTPS URL".to_string()
        }
        _ if stderr.contains("Protocol") && stderr.contains("disabled") => {
            "refused: the release host redirected to a non-HTTPS URL".to_string()
        }
        Some(code) => format!("the release fetch failed (curl exit {code})"),
        None => "the release fetch was terminated before it completed".to_string(),
    };
    Failure::new(EXIT_GENERIC, message)
}

/// Removes secret-shaped variables from the fetch child (proxy and CA
/// discovery keep working; no secret crosses into `curl`).
fn scrub_secret_env(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        let Ok(name) = name.into_string() else {
            continue;
        };
        let upper = name.to_ascii_uppercase();
        if upper.ends_with("_TOKEN") || upper.ends_with("_KEY") || upper.ends_with("_SECRET") {
            command.env_remove(&name);
        }
    }
}

/// Requires a 200 response; other statuses are typed refusals.
fn require_http_ok(url: &str, status: u16) -> Result<(), Failure> {
    if status == 200 {
        return Ok(());
    }
    let detail = match status {
        0 => "no HTTP status (the transfer did not complete)".to_string(),
        404 => "404: the object is not published".to_string(),
        401 | 403 => format!("{status}: access denied"),
        _ => format!("HTTP {status}"),
    };
    Err(Failure::new(EXIT_GENERIC, format!("{url}: {detail}")))
}

/// One bounded text fetch into a scratch file under the system temp dir.
fn fetch_text(
    probe: &Probe<'_>,
    base: &str,
    suffix: &str,
    max_bytes: u64,
) -> Result<String, Failure> {
    let url = format!("{base}/{suffix}");
    let scratch = scratch_path(probe, "text");
    let result = (|| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&scratch)
            .map_err(|error| {
                io_failure(
                    &format!("cannot create scratch file {}", scratch.display()),
                    &error,
                )
            })?;
        let status = run_curl(&url, &scratch, max_bytes)?;
        require_http_ok(&url, status)?;
        let bytes = read_capped(&scratch, max_bytes)?;
        String::from_utf8(bytes)
            .map_err(|_| Failure::new(EXIT_GENERIC, format!("{url}: response is not UTF-8")))
    })();
    let _ = std::fs::remove_file(&scratch);
    result
}

/// Unique scratch path in the system temp dir (fetch staging only).
fn scratch_path(probe: &Probe<'_>, tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = probe
        .env_value("TMPDIR")
        .map_or_else(std::env::temp_dir, PathBuf::from);
    base.join(format!(
        "bitty-upgrade-{tag}-{}-{sequence}.tmp",
        std::process::id()
    ))
}

/// Reads at most `max_bytes`, refusing anything larger or non-regular.
fn read_capped(path: &Path, max_bytes: u64) -> Result<Vec<u8>, Failure> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| io_failure(&path.display().to_string(), &error))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Failure::new(
            EXIT_PERM,
            format!(
                "refusing to read symlink or non-regular file: {}",
                path.display()
            ),
        ));
    }
    if metadata.len() > max_bytes {
        return Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "{}: {} bytes exceeds the {max_bytes} byte bound; refusing to read it",
                path.display(),
                metadata.len()
            ),
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| io_failure(&path.display().to_string(), &error))?;
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io_failure(&path.display().to_string(), &error))?;
    if bytes.len() as u64 > max_bytes {
        return Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "{}: response exceeds the {max_bytes} byte bound; refusing to read it",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}

/// Fetches and validates the published `vX.Y.Z` pointer.
fn fetch_latest_tag(probe: &Probe<'_>, base: &str) -> Result<String, Failure> {
    let raw = fetch_text(probe, base, LATEST_POINTER_SUFFIX, LATEST_POINTER_MAX_BYTES)?;
    let tag = raw.trim();
    if Semver::parse_tag(tag).is_none() {
        return Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "{base}/{LATEST_POINTER_SUFFIX} returned {tag:?}, which is not a stable vX.Y.Z tag"
            ),
        ));
    }
    Ok(tag.to_string())
}

// ---------------------------------------------------------------------------
// Release assets
// ---------------------------------------------------------------------------

/// Rust target triple of this build (the release layout names assets after it).
fn target_triple() -> Result<&'static str, Failure> {
    let triple = if cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "musl"
    )) {
        "x86_64-unknown-linux-musl"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "aarch64-pc-windows-msvc"
    } else {
        return Err(Failure::new(
            EXIT_GENERIC,
            "this platform has no published release asset; upgrade manually from the release page",
        ));
    };
    Ok(triple)
}

/// Shipped console companion proxy file name on Windows (`bitty#3224`).
const WINDOWS_COMPANION_FILE_NAME: &str = "bitty.com";
/// Prefix of retired running executables awaiting opportunistic sweep.
const RETIRED_PREFIX: &str = ".bitty-retired.";
/// Suffix of retired running executables awaiting opportunistic sweep.
const RETIRED_SUFFIX: &str = ".old";

/// Release asset name for one channel and target triple (`SHA256SUMS` uses
/// the same names).
fn asset_name_for_triple(channel: Channel, triple: &str) -> String {
    match channel {
        Channel::AppImage => format!("bitty-{triple}.AppImage"),
        _ if triple.contains("windows") => format!("bitty-{triple}.exe"),
        _ => format!("bitty-{triple}"),
    }
}

/// Windows console companion release asset name (`bitty-com-<triple>.exe`)
/// when `channel` and `triple` ship one (`Channel::Script` on Windows).
fn companion_asset_name_for_triple(channel: Channel, triple: &str) -> Option<String> {
    if channel == Channel::Script && triple.contains("windows") {
        Some(format!("bitty-com-{triple}.exe"))
    } else {
        None
    }
}

/// Installed companion binary path (`<bin_dir>/bitty.com`) for Windows script
/// installs.
fn companion_binary_path_for(channel: Channel, bin_dir: &Path, windows: bool) -> Option<PathBuf> {
    if windows && channel == Channel::Script {
        Some(bin_dir.join(WINDOWS_COMPANION_FILE_NAME))
    } else {
        None
    }
}

/// `bitty` -> `bitty.prev`, `Bitty.AppImage` -> `Bitty.AppImage.prev`,
/// `bitty.exe` -> `bitty.exe.prev`, `bitty.com` -> `bitty.com.prev`.
fn prev_path(binary: &Path) -> Result<PathBuf, Failure> {
    let name = binary.file_name().ok_or_else(|| {
        Failure::new(
            EXIT_GENERIC,
            format!("{} has no file name", binary.display()),
        )
    })?;
    let mut prev = name.to_os_string();
    prev.push(".prev");
    Ok(binary.with_file_name(prev))
}

/// Staged download path in the install directory (same filesystem, so the
/// final `rename(2)` is atomic).
fn staged_path(bin_dir: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    bin_dir.join(format!(
        ".bitty-upgrade.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Unique retirement path in `bin_dir` used to move aside an executing binary
/// or still-locked `.prev` backup so a replacement can take its name on NTFS.
fn retired_path(bin_dir: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    bin_dir.join(format!(
        "{RETIRED_PREFIX}{}.{}{RETIRED_SUFFIX}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Opportunistically removes stale `.bitty-retired.*.old` regular files left
/// behind by earlier upgrades or rollbacks whose processes have since exited.
/// Still-running retired binaries fail `remove_file` on Windows and are
/// silently skipped until a subsequent run.
fn sweep_retired_files(bin_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(bin_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.starts_with(RETIRED_PREFIX) || !name.ends_with(RETIRED_SUFFIX) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_file() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Verifies `bin_dir` is an existing non-symlink directory.
fn ensure_regular_install_dir(bin_dir: &Path) -> Result<(), Failure> {
    match std::fs::symlink_metadata(bin_dir) {
        Ok(meta) if meta.file_type().is_symlink() => Err(Failure::new(
            EXIT_PERM,
            format!(
                "refusing to write into symlink install directory: {}",
                bin_dir.display()
            ),
        )),
        Ok(meta) if meta.is_dir() => Ok(()),
        _ => Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "{} is not a directory; refusing to upgrade in place",
                bin_dir.display()
            ),
        )),
    }
}

fn ensure_overwrite_target_is_regular(path: &Path, label: &str) -> Result<(), Failure> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(Failure::new(
            EXIT_PERM,
            format!(
                "refusing to write through symlink {label}: {}",
                path.display()
            ),
        )),
        Ok(meta) if !meta.is_file() => Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "{} is not a regular file; refusing to overwrite it",
                path.display()
            ),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_failure(
            &format!("cannot stat {}", path.display()),
            &error,
        )),
    }
}

/// Vacates `path` if it exists as a regular non-symlink file: deletes it when
/// unlocked, or renames it to `retired_path(bin_dir)` when deletion fails
/// (for example on Windows when `prev` is still executing in an older window).
fn vacate_regular_path_with(
    path: &Path,
    label: &str,
    remove_fn: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Result<Option<PathBuf>, Failure> {
    ensure_overwrite_target_is_regular(path, label)?;
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_failure(
            &format!("cannot stat {}", path.display()),
            &error,
        )),
        Ok(_) => {
            if remove_fn(path).is_ok() {
                return Ok(None);
            }
            let bin_dir = path.parent().ok_or_else(|| {
                Failure::new(
                    EXIT_GENERIC,
                    format!("{} has no parent directory", path.display()),
                )
            })?;
            let retired = retired_path(bin_dir);
            std::fs::rename(path, &retired).map_err(|error| {
                io_failure(
                    &format!(
                        "cannot vacate {} (retiring to {} failed)",
                        path.display(),
                        retired.display()
                    ),
                    &error,
                )
            })?;
            Ok(Some(retired))
        }
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Replaces `binary` with `staged`, keeping the previous bytes as `prev`
/// (Unix copy-then-atomic-rename strategy).
#[cfg(all(test, unix))]
fn install_binary(staged: &Path, binary: &Path, prev: &Path) -> Result<(), Failure> {
    install_binary_with(staged, binary, prev, &mut |path| std::fs::remove_file(path))
}

fn install_binary_with(
    staged: &Path,
    binary: &Path,
    prev: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Result<(), Failure> {
    match std::fs::symlink_metadata(binary) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Failure::new(
                EXIT_PERM,
                format!("refusing to replace symlink binary: {}", binary.display()),
            ));
        }
        Ok(meta) if meta.is_file() => {}
        _ => {
            return Err(Failure::new(
                EXIT_GENERIC,
                format!(
                    "{} is not a regular file; refusing to replace it",
                    binary.display()
                ),
            ));
        }
    }
    match std::fs::symlink_metadata(staged) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Failure::new(
                EXIT_PERM,
                format!(
                    "refusing to install symlink staged binary: {}",
                    staged.display()
                ),
            ));
        }
        Ok(meta) if meta.is_file() => {}
        _ => {
            return Err(Failure::new(
                EXIT_GENERIC,
                format!(
                    "{} is not a regular file; refusing to install it",
                    staged.display()
                ),
            ));
        }
    }
    if staged.parent() != binary.parent() || prev.parent() != binary.parent() {
        return Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "refusing to install outside {}: {}",
                binary.parent().unwrap_or(Path::new(".")).display(),
                staged.display()
            ),
        ));
    }
    let retired_prev = vacate_regular_path_with(prev, "backup", remove_fn)?;
    if let Err(error) = std::fs::copy(binary, prev) {
        if let Some(old_prev) = retired_prev {
            let _ = std::fs::rename(&old_prev, prev);
        }
        return Err(io_failure(
            &format!("cannot back up {} to {}", binary.display(), prev.display()),
            &error,
        ));
    }
    if let Ok(handle) = std::fs::File::open(prev) {
        let _ = handle.sync_all();
    }
    std::fs::rename(staged, binary).map_err(|error| {
        io_failure(
            &format!(
                "cannot replace {} with {}",
                binary.display(),
                staged.display()
            ),
            &error,
        )
    })
}

/// Replaces `target` with `staged` using NTFS-safe same-directory rename-aside:
/// vacates `prev` (deleting or retiring it), moves live `target -> prev`, and
/// moves `staged -> target` (restoring `prev -> target` immediately if the
/// second rename fails). Returns `Ok(true)` when `target` previously existed
/// and was moved to `prev`, or `Ok(false)` when `!require_existing_target` and
/// `target` was freshly created.
fn swap_rename_aside_with(
    staged: &Path,
    target: &Path,
    prev: &Path,
    require_existing_target: bool,
    remove_fn: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Result<bool, Failure> {
    match std::fs::symlink_metadata(staged) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Failure::new(
                EXIT_PERM,
                format!(
                    "refusing to install symlink staged binary: {}",
                    staged.display()
                ),
            ));
        }
        Ok(meta) if meta.is_file() => {}
        _ => {
            return Err(Failure::new(
                EXIT_GENERIC,
                format!(
                    "{} is not a regular file; refusing to install it",
                    staged.display()
                ),
            ));
        }
    }
    if staged.parent() != target.parent() || prev.parent() != target.parent() {
        return Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "refusing to install outside {}: {}",
                target.parent().unwrap_or(Path::new(".")).display(),
                staged.display()
            ),
        ));
    }
    let target_exists = match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Failure::new(
                EXIT_PERM,
                format!("refusing to replace symlink binary: {}", target.display()),
            ));
        }
        Ok(meta) if meta.is_file() => true,
        Ok(_) => {
            return Err(Failure::new(
                EXIT_GENERIC,
                format!(
                    "{} is not a regular file; refusing to replace it",
                    target.display()
                ),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !require_existing_target => {
            false
        }
        Err(_) if require_existing_target => {
            return Err(Failure::new(
                EXIT_GENERIC,
                format!(
                    "{} is not a regular file; refusing to replace it",
                    target.display()
                ),
            ));
        }
        Err(error) => {
            return Err(io_failure(
                &format!("cannot stat {}", target.display()),
                &error,
            ));
        }
    };
    let retired_prev = vacate_regular_path_with(prev, "backup", remove_fn)?;
    if target_exists {
        if let Err(error) = std::fs::rename(target, prev) {
            if let Some(old_prev) = retired_prev {
                let _ = std::fs::rename(&old_prev, prev);
            }
            return Err(io_failure(
                &format!("cannot back up {} to {}", target.display(), prev.display()),
                &error,
            ));
        }
        if let Err(error) = std::fs::rename(staged, target) {
            let _ = std::fs::rename(prev, target);
            return Err(io_failure(
                &format!(
                    "cannot replace {} with {}",
                    target.display(),
                    staged.display()
                ),
                &error,
            ));
        }
        Ok(true)
    } else {
        std::fs::rename(staged, target).map_err(|error| {
            io_failure(
                &format!(
                    "cannot install {} to {}",
                    staged.display(),
                    target.display()
                ),
                &error,
            )
        })?;
        Ok(false)
    }
}

/// Undoes a completed binary swap on partial-upgrade or `--version` smoke
/// failure: vacates the newly installed `target` (removing or retiring it) and
/// restores `prev -> target` when `had_previous` is `true`.
fn undo_swap_with(
    target: &Path,
    prev: &Path,
    had_previous: bool,
    remove_fn: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Result<(), String> {
    vacate_regular_path_with(target, "binary", remove_fn).map_err(|failure| failure.message)?;
    if had_previous {
        std::fs::rename(prev, target).map_err(|error| format!("{}: {error}", prev.display()))?;
    }
    Ok(())
}

/// Moves a live `target` aside to `retired_path(bin_dir)` (when `target`
/// exists) and promotes `prev -> target`, restoring `retired -> target` if
/// promoting `prev` fails. Returns the retired path (when one was created) so
/// callers can commit multi-file rollbacks before best-effort deletion.
fn restore_from_prev_step(target: &Path, prev: &Path) -> Result<Option<PathBuf>, Failure> {
    ensure_overwrite_target_is_regular(target, "binary")?;
    let bin_dir = target.parent().ok_or_else(|| {
        Failure::new(
            EXIT_GENERIC,
            format!("{} has no parent directory", target.display()),
        )
    })?;
    let retired = match std::fs::symlink_metadata(target) {
        Ok(_) => {
            let retired = retired_path(bin_dir);
            std::fs::rename(target, &retired).map_err(|error| {
                io_failure(
                    &format!(
                        "cannot retire {} to {}",
                        target.display(),
                        retired.display()
                    ),
                    &error,
                )
            })?;
            Some(retired)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(io_failure(
                &format!("cannot stat {}", target.display()),
                &error,
            ));
        }
    };
    if let Err(error) = std::fs::rename(prev, target) {
        if let Some(ref retired_file) = retired {
            let _ = std::fs::rename(retired_file, target);
        }
        return Err(io_failure(
            &format!(
                "cannot restore {} over {}",
                prev.display(),
                target.display()
            ),
            &error,
        ));
    }
    Ok(retired)
}

/// `DETACHED_PROCESS` (`processthreadsapi.h`): prevents a console-subsystem
/// child (such as `bitty.com`) from inheriting the caller's console or
/// allocating a new console window during a background `--version` probe,
/// while `Stdio::piped()` wires `STARTF_USESTDHANDLES` so both `bitty.com` and
/// `bitty.exe` write `--version` directly into the captured stdout pipe.
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

/// Runs `<binary> --version` under [`VERSION_PROBE_TIMEOUT`] and returns the
/// bare semver it reports.
fn probe_version(binary: &Path) -> Result<Semver, Failure> {
    let mut command = Command::new(binary);
    command.arg("--version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(DETACHED_PROCESS);
    }
    let output = run_bounded(&mut command, VERSION_PROBE_TIMEOUT).ok_or_else(|| {
        Failure::new(
            EXIT_GENERIC,
            format!("{} did not answer `--version`", binary.display()),
        )
    })?;
    if !output.status.success() {
        return Err(Failure::new(
            EXIT_GENERIC,
            format!("{} --version failed ({})", binary.display(), output.status),
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    version_from_output(&text).ok_or_else(|| {
        Failure::new(
            EXIT_GENERIC,
            format!(
                "{} --version did not report a bitty version",
                binary.display()
            ),
        )
    })
}

/// Parses `bitty X.Y.Z (...)` from `--version` output.
fn version_from_output(text: &str) -> Option<Semver> {
    let token = text.split_whitespace().nth(1)?;
    Semver::parse(token)
}

/// Spawns a command with a hard deadline; `None` when it cannot start or
/// exceeds the deadline (killed by PID, never by pattern).
fn run_bounded(command: &mut Command, timeout: Duration) -> Option<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                return None;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

/// Short usage for `bitty upgrade` (help and fail-closed exit 2).
#[must_use]
pub fn upgrade_usage() -> String {
    "usage: bitty upgrade [--check | --rollback] [--dry-run] [--yes]\n\
     \n\
     \x20 --check     Read the published release tag and compare it with this\n\
     \x20             build (read-only; allowed under --safe). Exit 0 when\n\
     \x20             current, 1 when an update is available.\n\
     \x20 --dry-run   Detect the install source and print the plan; nothing is\n\
     \x20             downloaded or written.\n\
     \x20 --yes       Execute a delegated user-scoped command (Homebrew, Scoop,\n\
     \x20             AUR). Without it the command is printed only. System-owned\n\
     \x20             installs are never executed and exit 7.\n\
     \x20 --rollback  Restore bitty.prev (script/AppImage installs only) after\n\
     \x20             verifying that the backup reports a version.\n\
     \x20 -h, --help  Show this help.\n\
     \n\
     Script and AppImage installs download the matching release asset, verify\n\
     its sha256 against the release SHA256SUMS, and replace the binary\n\
     atomically (the previous binary stays as bitty.prev). Package-manager\n\
     installs are delegated, never fought: bitty prints the exact command and\n\
     never elevates. Upgrade docs:\n\
     <https://github.com/bitty-terminal/bitty/blob/main/packaging/upgrade.md>."
        .to_string()
}

/// `bitty upgrade` entry point (dispatched before config load).
pub fn run_cli(args: &Args) -> i32 {
    let probe = Probe::from_process();
    match run(args, &probe) {
        Ok(code) => code,
        Err(failure) => {
            eprintln!("bitty upgrade: {}", failure.message);
            if failure.code == EXIT_USAGE {
                eprintln!("{}", upgrade_usage());
            }
            failure.code
        }
    }
}

fn run(args: &Args, probe: &Probe<'_>) -> Outcome {
    if let Some(extra) = args.upgrade_args.first() {
        return Err(Failure::usage(format!(
            "unexpected argument {extra:?}; `bitty upgrade` takes flags only"
        )));
    }
    let check = args.upgrade_check;
    let dry_run = args.upgrade_dry_run;
    let yes = args.upgrade_yes;
    let rollback = args.upgrade_rollback;

    if check && (rollback || yes || dry_run) {
        return Err(Failure::usage(
            "--check is read-only and cannot be combined with --rollback, --yes, or --dry-run",
        ));
    }
    if rollback && yes {
        return Err(Failure::usage(
            "--rollback takes no --yes: it never runs a package manager",
        ));
    }
    if args.safe && !check && !dry_run {
        return Err(Failure::new(
            EXIT_PERM,
            "safe mode is read-only: `bitty upgrade --check` reports versions and `bitty upgrade --dry-run` prints the plan; nothing is written or downloaded",
        ));
    }

    let base = cdn_base(probe)?;
    if check {
        return check_only(probe, &base);
    }

    let detection = detect(probe);
    println!(
        "bitty upgrade — install source: {} ({})",
        detection.channel.token(),
        detection.evidence
    );
    if rollback {
        return rollback_install(probe, &detection, dry_run);
    }
    if detection.channel == Channel::Unknown {
        return Err(Failure::new(EXIT_GENERIC, unknown_channel_message()));
    }
    // Delegated channels never need the release pointer: a package manager
    // owns the version, and a system-owned install must refuse before any
    // network access. `--check` is the read-only version comparison.
    if !detection.channel.is_self_managed() {
        return delegate(probe, &detection, dry_run, yes);
    }
    let tag = fetch_latest_tag(probe, &base)?;
    let running = running_semver()?;
    let latest = Semver::parse_tag(&tag).ok_or_else(|| {
        Failure::new(
            EXIT_GENERIC,
            format!("published tag {tag:?} is not a stable vX.Y.Z release"),
        )
    })?;
    println!("  installed: {running}");
    println!("  latest:    {latest}");
    if latest <= running {
        println!("bitty {running} is current; nothing to do");
        return Ok(EXIT_OK);
    }
    self_update(probe, &detection, &base, &tag, running, latest, dry_run)
}

/// `--check`: read-only version comparison.
fn check_only(probe: &Probe<'_>, base: &str) -> Outcome {
    let tag = fetch_latest_tag(probe, base)?;
    let running = running_semver()?;
    let latest = Semver::parse_tag(&tag).ok_or_else(|| {
        Failure::new(
            EXIT_GENERIC,
            format!("published tag {tag:?} is not a stable vX.Y.Z release"),
        )
    })?;
    println!("installed: {running}");
    println!("latest:    {latest}");
    if latest > running {
        println!("update available: run `bitty upgrade`");
        Ok(EXIT_UPDATE_AVAILABLE)
    } else {
        println!("bitty {running} is current");
        Ok(EXIT_OK)
    }
}

/// Downloads, SHA-256 verifies, syncs, and marks executable one staged release
/// asset inside `bin_dir`. Removes the staged file on any error.
fn stage_verified_asset<FDownload>(
    bin_dir: &Path,
    asset: &str,
    asset_url: &str,
    expected_digest: &str,
    download_asset: &mut FDownload,
) -> Result<PathBuf, Failure>
where
    FDownload: FnMut(&str, &Path) -> Result<(), Failure>,
{
    let staged = staged_path(bin_dir);
    let result = (|| -> Result<(), Failure> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .map_err(|error| {
                io_failure(
                    &format!("cannot create staged download {}", staged.display()),
                    &error,
                )
            })?;
        download_asset(asset_url, &staged)?;
        let actual = sha256_file(&staged)
            .map_err(|error| io_failure(&format!("cannot hash {}", staged.display()), &error))?;
        if !actual.eq_ignore_ascii_case(expected_digest) {
            return Err(Failure::new(
                EXIT_GENERIC,
                format!(
                    "checksum mismatch for {asset}: expected {expected_digest}, got {actual}; the installed binary was not changed"
                ),
            ));
        }
        if let Ok(handle) = std::fs::File::open(&staged) {
            let _ = handle.sync_all();
        }
        make_executable(&staged).map_err(|error| {
            io_failure(
                &format!("cannot mark {} executable", staged.display()),
                &error,
            )
        })?;
        Ok(())
    })();
    if let Err(failure) = result {
        let _ = std::fs::remove_file(&staged);
        return Err(failure);
    }
    Ok(staged)
}

/// Self-managed update: fetch, verify, replace atomically, report.
fn self_update(
    probe: &Probe<'_>,
    detection: &Detection,
    base: &str,
    tag: &str,
    running: Semver,
    latest: Semver,
    dry_run: bool,
) -> Outcome {
    let triple = target_triple()?;
    self_update_with(
        probe.env,
        detection,
        base,
        tag,
        running,
        latest,
        dry_run,
        triple,
        cfg!(windows),
        || {
            fetch_text(
                probe,
                base,
                &format!("releases/{tag}/SHA256SUMS"),
                SHA256SUMS_MAX_BYTES,
            )
        },
        |url, dest| {
            let status = run_curl(url, dest, ASSET_MAX_BYTES)?;
            require_http_ok(url, status)
        },
        probe_version,
        |path| std::fs::remove_file(path),
    )
}

/// Platform- and transport-parameterized self-update workflow so Windows
/// dual-binary (`bitty.exe` + `bitty.com`) rename-aside, dry-run, verification,
/// and rollback-on-failure paths are unit-tested on every OS.
#[allow(clippy::too_many_arguments)]
fn self_update_with<FSums, FDownload, FProbe, FRemove>(
    env: &dyn Fn(&str) -> Option<String>,
    detection: &Detection,
    base: &str,
    tag: &str,
    running: Semver,
    latest: Semver,
    dry_run: bool,
    triple: &str,
    windows: bool,
    fetch_sums: FSums,
    mut download_asset: FDownload,
    mut version_probe: FProbe,
    mut remove_fn: FRemove,
) -> Outcome
where
    FSums: FnOnce() -> Result<String, Failure>,
    FDownload: FnMut(&str, &Path) -> Result<(), Failure>,
    FProbe: FnMut(&Path) -> Result<Semver, Failure>,
    FRemove: FnMut(&Path) -> std::io::Result<()>,
{
    let location = detection.location.as_ref().ok_or_else(|| {
        Failure::new(
            EXIT_GENERIC,
            format!(
                "{} install has no self-managed location",
                detection.channel.token()
            ),
        )
    })?;
    let asset = asset_name_for_triple(detection.channel, triple);
    let asset_url = format!("{base}/releases/{tag}/{asset}");
    let sums_url = format!("{base}/releases/{tag}/SHA256SUMS");
    let prev = prev_path(&location.binary)?;
    let companion_plan = match (
        companion_asset_name_for_triple(detection.channel, triple),
        companion_binary_path_for(detection.channel, &location.bin_dir, windows),
    ) {
        (Some(comp_asset), Some(comp_bin)) => {
            let comp_prev = prev_path(&comp_bin)?;
            Some((comp_asset, comp_bin, comp_prev))
        }
        _ => None,
    };

    println!("  plan: download {asset_url}");
    if let Some((comp_asset, comp_bin, comp_prev)) = &companion_plan {
        let comp_url = format!("{base}/releases/{tag}/{comp_asset}");
        println!("        download {comp_url}");
        println!(
            "        verify sha256 from SHA256SUMS, replace {} (backup {}) and {} (backup {})",
            location.binary.display(),
            prev.display(),
            comp_bin.display(),
            comp_prev.display()
        );
    } else {
        println!(
            "        verify sha256 from SHA256SUMS, replace {} (backup {})",
            location.binary.display(),
            prev.display()
        );
    }
    if dry_run {
        println!("dry-run: nothing was downloaded or written");
        return Ok(EXIT_OK);
    }

    ensure_regular_install_dir(&location.bin_dir)?;
    ensure_overwrite_target_is_regular(&location.binary, "binary")?;
    if !is_regular_file(&location.binary) {
        return Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "{} is not a regular file; refusing to replace it",
                location.binary.display()
            ),
        ));
    }
    ensure_overwrite_target_is_regular(&prev, "backup")?;
    if let Some((_, comp_bin, comp_prev)) = &companion_plan {
        ensure_overwrite_target_is_regular(comp_bin, "companion binary")?;
        ensure_overwrite_target_is_regular(comp_prev, "companion backup")?;
    }

    sweep_retired_files(&location.bin_dir);

    let sums = fetch_sums()?;
    let expected = digest_for(&sums, &asset).ok_or_else(|| {
        Failure::new(
            EXIT_GENERIC,
            format!(
                "{sums_url} has no unambiguous entry for {asset}; refusing to install an unverified asset"
            ),
        )
    })?;
    let companion_expected = if let Some((comp_asset, _, _)) = &companion_plan {
        let digest = digest_for(&sums, comp_asset).ok_or_else(|| {
            Failure::new(
                EXIT_GENERIC,
                format!(
                    "{sums_url} has no unambiguous entry for {comp_asset}; refusing to install an unverified asset"
                ),
            )
        })?;
        Some(digest)
    } else {
        None
    };

    let staged_exe = stage_verified_asset(
        &location.bin_dir,
        &asset,
        &asset_url,
        &expected,
        &mut download_asset,
    )?;
    let staged_com = if let (Some((comp_asset, _, _)), Some(comp_expected)) =
        (&companion_plan, companion_expected.as_deref())
    {
        let comp_url = format!("{base}/releases/{tag}/{comp_asset}");
        match stage_verified_asset(
            &location.bin_dir,
            comp_asset,
            &comp_url,
            comp_expected,
            &mut download_asset,
        ) {
            Ok(path) => Some(path),
            Err(failure) => {
                let _ = std::fs::remove_file(&staged_exe);
                return Err(failure);
            }
        }
    } else {
        None
    };

    let had_prev_com = if windows {
        if let Err(failure) =
            swap_rename_aside_with(&staged_exe, &location.binary, &prev, true, &mut remove_fn)
        {
            let _ = std::fs::remove_file(&staged_exe);
            if let Some(ref com_tmp) = staged_com {
                let _ = std::fs::remove_file(com_tmp);
            }
            return Err(failure);
        }
        if let (Some((_, comp_bin, comp_prev)), Some(com_tmp)) = (&companion_plan, &staged_com) {
            match swap_rename_aside_with(com_tmp, comp_bin, comp_prev, false, &mut remove_fn) {
                Ok(had_prev) => Some(had_prev),
                Err(failure) => {
                    let _ = std::fs::remove_file(com_tmp);
                    let _ = undo_swap_with(&location.binary, &prev, true, &mut remove_fn);
                    return Err(failure);
                }
            }
        } else {
            None
        }
    } else {
        if let Err(failure) =
            install_binary_with(&staged_exe, &location.binary, &prev, &mut remove_fn)
        {
            let _ = std::fs::remove_file(&staged_exe);
            return Err(failure);
        }
        None
    };

    let smoke_result = version_probe(&location.binary).and_then(|exe_version| {
        if let Some((_, comp_bin, _)) = &companion_plan {
            version_probe(comp_bin)?;
        }
        Ok(exe_version)
    });
    if let Err(failure) = smoke_result {
        let comp_restore = if let (Some((_, comp_bin, comp_prev)), Some(had_prev)) =
            (&companion_plan, had_prev_com)
        {
            undo_swap_with(comp_bin, comp_prev, had_prev, &mut remove_fn)
        } else {
            Ok(())
        };
        let exe_restore = undo_swap_with(&location.binary, &prev, true, &mut remove_fn);
        return Err(Failure::new(
            EXIT_GENERIC,
            match (exe_restore, comp_restore) {
                (Ok(()), Ok(())) => format!(
                    "the new binary failed its `--version` smoke ({}) and was rolled back",
                    failure.message
                ),
                (Err(error), _) | (_, Err(error)) => format!(
                    "the new binary failed its `--version` smoke ({}) and the backup could not be restored: {error}",
                    failure.message
                ),
            },
        ));
    }

    refresh_marker(env, location, &latest);
    println!("upgraded bitty {running} -> {latest}");
    println!("  binary: {}", location.binary.display());
    if let Some((_, comp_bin, _)) = &companion_plan {
        println!("  companion: {}", comp_bin.display());
    }
    println!(
        "  backup: {} (restore with `bitty upgrade --rollback`)",
        prev.display()
    );
    if let Some((_, _, comp_prev)) = &companion_plan {
        if comp_prev.exists() {
            println!("  companion backup: {}", comp_prev.display());
        }
    }
    Ok(EXIT_OK)
}

/// Delegated channels: print the exact command; execute user-scoped ones only
/// with `--yes`; never execute a system-owned one.
fn delegate(probe: &Probe<'_>, detection: &Detection, dry_run: bool, yes: bool) -> Outcome {
    let channel = detection.channel;
    let command = channel
        .delegated_command(detection.helper.as_deref())
        .ok_or_else(|| {
            Failure::new(
                EXIT_GENERIC,
                format!("{} has no upgrade command", channel.token()),
            )
        })?;
    println!("  command: {command}");
    if dry_run {
        // A plan never carries the permission class: nothing was attempted.
        println!("dry-run: nothing was executed");
        return Ok(EXIT_OK);
    }
    if channel.is_system_owned() {
        return Err(Failure::new(
            EXIT_PERM,
            format!("{command} is system-owned: bitty never elevates. Run it yourself."),
        ));
    }
    if !yes {
        println!("not executed: pass --yes to run `{command}`");
        return Ok(EXIT_OK);
    }
    let tool_path = if cfg!(windows) && channel == Channel::Scoop {
        probe.which("scoop")
    } else {
        None
    };
    let argv = channel
        .delegated_argv(detection.helper.as_deref(), tool_path.as_deref())
        .ok_or_else(|| {
            Failure::new(
                EXIT_GENERIC,
                format!("{} has no executable upgrade command", channel.token()),
            )
        })?;
    let status = Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .map_err(|error| {
            Failure::new(
                EXIT_GENERIC,
                format!("cannot run `{}`: {error}", argv[0].to_string_lossy()),
            )
        })?;
    if status.success() {
        println!("{command} completed");
        Ok(EXIT_OK)
    } else {
        Err(Failure::new(
            EXIT_GENERIC,
            format!("`{command}` failed ({status})"),
        ))
    }
}

/// `--rollback`: restore the verified backup over the current binary.
fn rollback_install(probe: &Probe<'_>, detection: &Detection, dry_run: bool) -> Outcome {
    rollback_install_with(
        probe.env,
        detection,
        dry_run,
        cfg!(windows),
        probe_version,
        |path| std::fs::remove_file(path),
    )
}

/// Platform- and probe-parameterized `--rollback` workflow so Windows
/// rename-aside restoration of `bitty.exe.prev` (+ `bitty.com.prev`) while
/// currently executing is unit-tested on every OS.
fn rollback_install_with<FProbe, FRemove>(
    env: &dyn Fn(&str) -> Option<String>,
    detection: &Detection,
    dry_run: bool,
    windows: bool,
    mut version_probe: FProbe,
    mut remove_fn: FRemove,
) -> Outcome
where
    FProbe: FnMut(&Path) -> Result<Semver, Failure>,
    FRemove: FnMut(&Path) -> std::io::Result<()>,
{
    if !detection.channel.is_self_managed() {
        return Err(Failure::new(
            EXIT_GENERIC,
            format!(
                "rollback is only supported for script and AppImage installs (detected {}); use the channel's own downgrade path",
                detection.channel.token()
            ),
        ));
    }
    let location = detection
        .location
        .as_ref()
        .ok_or_else(|| Failure::new(EXIT_GENERIC, "install location is unknown"))?;
    ensure_regular_install_dir(&location.bin_dir)?;
    let prev = prev_path(&location.binary)?;
    match std::fs::symlink_metadata(&prev) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Failure::new(
                EXIT_PERM,
                format!("refusing to restore symlink backup: {}", prev.display()),
            ));
        }
        Ok(meta) if meta.is_file() => {}
        _ => {
            return Err(Failure::new(
                EXIT_GENERIC,
                format!("no backup at {}; nothing to roll back", prev.display()),
            ));
        }
    }
    ensure_overwrite_target_is_regular(&location.binary, "binary")?;

    let companion_restore = if let Some(comp_bin) =
        companion_binary_path_for(detection.channel, &location.bin_dir, windows)
    {
        let comp_prev = prev_path(&comp_bin)?;
        match std::fs::symlink_metadata(&comp_prev) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Failure::new(
                    EXIT_PERM,
                    format!(
                        "refusing to restore symlink companion backup: {}",
                        comp_prev.display()
                    ),
                ));
            }
            Ok(meta) if meta.is_file() => {
                ensure_overwrite_target_is_regular(&comp_bin, "companion binary")?;
                Some((comp_bin, comp_prev))
            }
            Ok(_) => {
                return Err(Failure::new(
                    EXIT_GENERIC,
                    format!(
                        "{} is not a regular file; refusing to restore it",
                        comp_prev.display()
                    ),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(io_failure(
                    &format!("cannot stat {}", comp_prev.display()),
                    &error,
                ));
            }
        }
    } else {
        None
    };

    let backup = version_probe(&prev).map_err(|failure| {
        Failure::new(
            EXIT_GENERIC,
            format!(
                "{} does not run as a bitty binary ({}); refusing to restore it",
                prev.display(),
                failure.message
            ),
        )
    })?;
    println!("  backup: {} (reports bitty {backup})", prev.display());
    if let Some((_, comp_prev)) = &companion_restore {
        println!("  companion backup: {}", comp_prev.display());
    }
    if dry_run {
        println!("dry-run: nothing was written");
        return Ok(EXIT_OK);
    }

    sweep_retired_files(&location.bin_dir);
    let retired_exe = restore_from_prev_step(&location.binary, &prev)?;
    let retired_com = if let Some((comp_bin, comp_prev)) = &companion_restore {
        match restore_from_prev_step(comp_bin, comp_prev) {
            Ok(retired) => retired,
            Err(failure) => {
                let _ = std::fs::rename(&location.binary, &prev);
                if let Some(ref ret_exe) = retired_exe {
                    let _ = std::fs::rename(ret_exe, &location.binary);
                }
                return Err(failure);
            }
        }
    } else {
        None
    };

    if let Some(ret_exe) = retired_exe {
        let _ = remove_fn(&ret_exe);
    }
    if let Some(ret_com) = retired_com {
        let _ = remove_fn(&ret_com);
    }

    refresh_marker(env, location, &backup);
    println!("rolled back to bitty {backup}");
    println!("  binary: {}", location.binary.display());
    if let Some((comp_bin, _)) = &companion_restore {
        println!("  companion: {}", comp_bin.display());
    }
    Ok(EXIT_OK)
}

/// Unknown-channel refusal: every manual path, plus the docs link.
fn unknown_channel_message() -> String {
    format!(
        "cannot detect how bitty was installed. Upgrade manually:\n\
         \x20 install script: curl -fsSL https://cdn.bitty.run/install/install.sh | bash\n\
         \x20 Windows script: irm https://cdn.bitty.run/install/install.ps1 | iex\n\
         \x20 Homebrew:       brew upgrade bitty\n\
         \x20 Scoop:          scoop update bitty\n\
         \x20 package manager: use your distribution's upgrade command\n\
         docs: {UPGRADE_DOCS_URL}"
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Self-removing scratch directory.
    struct Scratch {
        path: PathBuf,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "bitty-upgrade-unit-{tag}-{}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create scratch dir");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[cfg(unix)]
    fn write_stub(dir: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write stub");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub");
    }

    #[cfg(unix)]
    fn detect_with(
        exe: PathBuf,
        path_dirs: Vec<PathBuf>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Detection {
        detect(&Probe {
            exe,
            path_dirs,
            env,
        })
    }

    #[test]
    fn semver_parses_and_orders_stable_versions() {
        assert_eq!(
            Semver::parse("0.0.27"),
            Some(Semver {
                major: 0,
                minor: 0,
                patch: 27
            })
        );
        assert_eq!(Semver::parse("v1.2.3"), Semver::parse("1.2.3"));
        assert!(Semver::parse("1.2.3-rc.1").is_none());
        assert!(Semver::parse("1.2.3+build").is_none());
        assert!(Semver::parse("1.2").is_none());
        assert!(Semver::parse("1.2.3.4").is_none());
        assert!(Semver::parse("1.2.x").is_none());
        assert!(Semver::parse("").is_none());
        assert!(Semver::parse_tag("0.0.27").is_none());
        assert!(Semver::parse_tag("v0.0.27").is_some());
        assert!(Semver::parse("0.0.9") < Semver::parse("0.0.10"));
    }

    #[test]
    fn sha256sums_requires_one_unambiguous_entry() {
        let sums = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  bitty-x86_64-unknown-linux-gnu
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  bitty-aarch64-unknown-linux-gnu
";
        assert_eq!(
            digest_for(sums, "bitty-x86_64-unknown-linux-gnu").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            digest_for(sums, "bitty-aarch64-unknown-linux-gnu").as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert!(digest_for(sums, "bitty-x86_64-apple-darwin").is_none());
        assert!(digest_for(sums, "bitty-x86_64-unknown-linux-gn").is_none());
        let binary_mode = format!("{} *bitty-x86_64-unknown-linux-gnu\n", "c".repeat(64));
        assert!(digest_for(&binary_mode, "bitty-x86_64-unknown-linux-gnu").is_some());
        let duplicate = format!("{0}  asset\n{0}  asset\n", "d".repeat(64));
        assert!(digest_for(&duplicate, "asset").is_none());
        let short = "abc  asset\n";
        assert!(digest_for(short, "asset").is_none());
        assert!(digest_for("", "asset").is_none());
    }

    #[test]
    fn marker_round_trips_and_rejects_malformed_input() {
        let marker = Marker {
            channel: "script".to_string(),
            prefix: "/home/user/.local".to_string(),
            bin_dir: "/home/user/.local/bin".to_string(),
            version: "0.0.27".to_string(),
            binary_sha256: "a".repeat(64),
            installed_at: "2026-11-06T10:00:00Z".to_string(),
        };
        let json = marker.to_json();
        assert_eq!(Marker::parse(&json), Some(marker.clone()));
        // Escaped quote/backslash survive a round trip.
        let escaped = Marker {
            prefix: "/opt/we\"ird\\path".to_string(),
            ..marker.clone()
        };
        assert_eq!(Marker::parse(&escaped.to_json()), Some(escaped));
        assert!(Marker::parse("{}").is_none());
        assert!(Marker::parse("{\"channel\":\"script\"}").is_none());
        assert!(Marker::parse("not json").is_none());
        assert!(Marker::parse("{\"channel\":\"script\",}").is_none());
        assert!(Marker::parse(&format!("{json} trailing")).is_none());
    }

    #[test]
    fn iso8601_matches_known_epochs() {
        assert_eq!(iso8601_utc(UNIX_EPOCH), "1970-01-01T00:00:00Z".to_string());
        assert_eq!(
            iso8601_utc(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "2023-11-14T22:13:20Z".to_string()
        );
        assert_eq!(
            iso8601_utc(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29T00:00:00Z".to_string()
        );
    }

    #[test]
    fn curl_argv_pins_https_and_bounds() {
        let argv = curl_argv(
            "https://cdn.bitty.run/releases/v0.0.27/bitty-x86_64-unknown-linux-gnu",
            Path::new("/tmp/staged"),
            ASSET_MAX_BYTES,
        )
        .expect("https argv");
        assert!(argv.iter().any(|arg| arg == "=https"));
        assert!(argv.iter().any(|arg| arg == "=https"));
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--proto-redir", "=https"])
        );
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--max-filesize", "268435456"])
        );
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--connect-timeout", "15"])
        );
        assert!(argv.windows(2).any(|pair| pair == ["--max-redirs", "3"]));
        assert!(!argv.iter().any(|arg| arg == "--insecure"));
        assert!(!argv.iter().any(|arg| arg == "--cacert"));
        assert!(curl_argv("http://example.com/x", Path::new("/tmp/s"), 1).is_err());
        let loopback = curl_argv("http://127.0.0.1:8080/x", Path::new("/tmp/s"), 1)
            .expect("loopback http argv");
        assert!(loopback.iter().any(|arg| arg == "=https,http"));
        assert!(
            loopback
                .windows(2)
                .any(|pair| pair == ["--proto-redir", "=https"])
        );
    }

    #[test]
    fn marker_path_follows_the_platform_data_dir() {
        let env = env_map(&[
            ("XDG_DATA_HOME", "/data"),
            ("HOME", "/home/user"),
            ("LOCALAPPDATA", "/local"),
        ]);
        let lookup = |key: &str| env.get(key).cloned();
        let path = marker_path(&lookup).expect("marker path");
        if cfg!(windows) {
            assert!(path.ends_with("bitty/install.json") || path.ends_with("bitty\\install.json"));
        } else {
            assert_eq!(path, PathBuf::from("/data/bitty/install.json"));
        }
        // `marker_path` resolves under `%LOCALAPPDATA%` on Windows and through
        // `$XDG_DATA_HOME` / `$HOME/.local/share` elsewhere, so each platform
        // gets its own literal expectation rather than one shared guess.
        if cfg!(windows) {
            let local = env_map(&[("LOCALAPPDATA", "/local")]);
            let lookup = |key: &str| local.get(key).cloned();
            let path = marker_path(&lookup).expect("windows marker path");
            assert!(path.ends_with("bitty/install.json") || path.ends_with("bitty\\install.json"));
            // Neither a relative `XDG_DATA_HOME` nor `HOME` substitutes for
            // `LOCALAPPDATA` on Windows: the resolver refuses instead of
            // guessing a location the installer would not have used.
            let relative = env_map(&[("XDG_DATA_HOME", "relative"), ("HOME", "/home/user")]);
            let lookup = |key: &str| relative.get(key).cloned();
            assert!(marker_path(&lookup).is_none());
        } else {
            let relative = env_map(&[("XDG_DATA_HOME", "relative"), ("HOME", "/home/user")]);
            let lookup = |key: &str| relative.get(key).cloned();
            let path = marker_path(&lookup).expect("fallback marker path");
            assert_eq!(
                path,
                PathBuf::from("/home/user/.local/share/bitty/install.json")
            );
        }
        let empty: HashMap<String, String> = HashMap::new();
        let lookup = |key: &str| empty.get(key).cloned();
        assert!(marker_path(&lookup).is_none());
    }

    #[test]
    fn version_output_parsing() {
        assert_eq!(
            version_from_output("bitty 0.0.27 (stable abc1234)"),
            Semver::parse("0.0.27")
        );
        assert!(version_from_output("0.0.27").is_none());
        assert!(version_from_output("bitty dev").is_none());
    }

    #[test]
    fn package_query_parsing() {
        assert_eq!(
            package_from_pacman_query("/usr/bin/bitty is owned by bitty 0.0.27-1"),
            Some("bitty".to_string())
        );
        assert_eq!(package_from_pacman_query("error: No package owns /x"), None);
    }

    #[test]
    fn path_prefix_is_component_wise() {
        assert!(path_starts_with(
            Path::new("/opt/homebrew/Cellar/bitty/0.0.27/bin/bitty"),
            Path::new("/opt/homebrew/Cellar/bitty")
        ));
        assert!(!path_starts_with(
            Path::new("/opt/homebrew/Cellar/bitty-extra/0.0.27/bin/bitty"),
            Path::new("/opt/homebrew/Cellar/bitty")
        ));
        assert!(path_starts_with(
            Path::new("/nix/store"),
            Path::new("/nix/store")
        ));
    }

    #[test]
    fn unknown_channel_names_manual_paths_and_docs() {
        let message = unknown_channel_message();
        assert!(message.contains("install.sh"));
        assert!(message.contains("brew upgrade bitty"));
        assert!(message.contains(UPGRADE_DOCS_URL));
    }

    /// The required detection table: one stub per channel, plus `unknown`.
    #[cfg(unix)]
    #[test]
    fn detection_table_covers_every_channel_and_unknown() {
        let scratch = Scratch::new("detect");
        let stubs = scratch.join("stubs");
        std::fs::create_dir_all(&stubs).expect("stub dir");

        // script: marker names the binary's directory.
        let script_bin = scratch.join("script/bin");
        std::fs::create_dir_all(&script_bin).expect("script bin");
        let script_exe = script_bin.join("bitty");
        std::fs::write(&script_exe, b"#!/bin/sh\nexit 0\n").expect("script exe");
        let marker = Marker {
            channel: "script".to_string(),
            prefix: scratch.join("script").display().to_string(),
            bin_dir: script_bin.display().to_string(),
            version: "0.0.27".to_string(),
            binary_sha256: "a".repeat(64),
            installed_at: "2026-11-06T10:00:00Z".to_string(),
        };
        let marker_file = scratch.join("data/bitty/install.json");
        marker.write(&marker_file).expect("write marker");
        let script_env = env_map(&[
            ("XDG_DATA_HOME", &scratch.join("data").display().to_string()),
            ("HOME", &scratch.path.display().to_string()),
        ]);
        let lookup = |key: &str| script_env.get(key).cloned();
        let detection = detect_with(script_exe.clone(), vec![stubs.clone()], &lookup);
        assert_eq!(detection.channel, Channel::Script);
        assert_eq!(
            detection
                .location
                .as_ref()
                .map(|location| location.bin_dir.clone()),
            Some(script_bin.clone())
        );

        // appimage: $APPIMAGE is the running file.
        let appimage = scratch.join("apps/Bitty.AppImage");
        std::fs::create_dir_all(appimage.parent().expect("appimage dir")).expect("appimage dir");
        std::fs::write(&appimage, b"#!/bin/sh\nexit 0\n").expect("appimage file");
        let appimage_env = env_map(&[("APPIMAGE", &appimage.display().to_string())]);
        let lookup = |key: &str| appimage_env.get(key).cloned();
        assert_eq!(
            detect_with(appimage.clone(), vec![stubs.clone()], &lookup).channel,
            Channel::AppImage
        );

        // homebrew: cellar layout plus `brew` on PATH.
        write_stub(&stubs, "brew", "#!/bin/sh\nexit 0\n");
        let cellar = scratch.join("cellar");
        let brew_exe = cellar.join("bitty/0.0.27/bin/bitty");
        std::fs::create_dir_all(brew_exe.parent().expect("brew bin")).expect("brew bin");
        std::fs::write(&brew_exe, b"x").expect("brew exe");
        let brew_env = env_map(&[
            ("HOMEBREW_CELLAR", &cellar.display().to_string()),
            ("HOME", &scratch.path.display().to_string()),
        ]);
        let lookup = |key: &str| brew_env.get(key).cloned();
        assert_eq!(
            detect_with(brew_exe.clone(), vec![stubs.clone()], &lookup).channel,
            Channel::Homebrew
        );

        // scoop: app layout plus `scoop` on PATH.
        write_stub(&stubs, "scoop", "#!/bin/sh\nexit 0\n");
        let scoop_root = scratch.join("scoop");
        let scoop_exe = scoop_root.join("apps/bitty/current/bitty.exe");
        std::fs::create_dir_all(scoop_exe.parent().expect("scoop bin")).expect("scoop bin");
        std::fs::write(&scoop_exe, b"x").expect("scoop exe");
        let scoop_env = env_map(&[("SCOOP", &scoop_root.display().to_string())]);
        let lookup = |key: &str| scoop_env.get(key).cloned();
        assert_eq!(
            detect_with(scoop_exe.clone(), vec![stubs.clone()], &lookup).channel,
            Channel::Scoop
        );

        // nix: store path (no tool needed).
        let store = scratch.join("nix/store");
        let nix_exe = store.join("abc-bitty-0.0.27/bin/bitty");
        std::fs::create_dir_all(nix_exe.parent().expect("nix bin")).expect("nix bin");
        std::fs::write(&nix_exe, b"x").expect("nix exe");
        let nix_env = env_map(&[("NIX_STORE_DIR", &store.display().to_string())]);
        let lookup = |key: &str| nix_env.get(key).cloned();
        assert_eq!(
            detect_with(nix_exe.clone(), vec![stubs.clone()], &lookup).channel,
            Channel::Nix
        );

        // apt: dpkg-query owns the binary.
        let apt_bin = scratch.join("apt/bin");
        std::fs::create_dir_all(&apt_bin).expect("apt bin");
        let apt_exe = apt_bin.join("bitty");
        std::fs::write(&apt_exe, b"x").expect("apt exe");
        let dpkg_stubs = scratch.join("dpkg-stubs");
        std::fs::create_dir_all(&dpkg_stubs).expect("dpkg stubs");
        write_stub(&dpkg_stubs, "dpkg-query", "#!/bin/sh\nexit 0\n");
        let empty_env: HashMap<String, String> = HashMap::new();
        let lookup = |key: &str| empty_env.get(key).cloned();
        assert_eq!(
            detect_with(apt_exe.clone(), vec![dpkg_stubs.clone()], &lookup).channel,
            Channel::Apt
        );

        // dnf / rpm: rpm owns the binary; `dnf` decides the verb.
        let rpm_stubs = scratch.join("rpm-stubs");
        std::fs::create_dir_all(&rpm_stubs).expect("rpm stubs");
        write_stub(&rpm_stubs, "rpm", "#!/bin/sh\nexit 0\n");
        assert_eq!(
            detect_with(apt_exe.clone(), vec![rpm_stubs.clone()], &lookup).channel,
            Channel::Rpm
        );
        write_stub(&rpm_stubs, "dnf", "#!/bin/sh\nexit 0\n");
        assert_eq!(
            detect_with(apt_exe.clone(), vec![rpm_stubs.clone()], &lookup).channel,
            Channel::Dnf
        );

        // pacman: repository package.
        let pacman_stubs = scratch.join("pacman-stubs");
        std::fs::create_dir_all(&pacman_stubs).expect("pacman stubs");
        write_stub(
            &pacman_stubs,
            "pacman",
            "#!/bin/sh\ncase \"$*\" in\n  *-Qo*) echo \"/usr/bin/bitty is owned by bitty 0.0.27-1\"; exit 0;;\n  *-Si*) exit 0;;\nesac\nexit 1\n",
        );
        let detection = detect_with(apt_exe.clone(), vec![pacman_stubs.clone()], &lookup);
        assert_eq!(detection.channel, Channel::Pacman);

        // aur: owned by pacman, absent from the configured repositories.
        write_stub(
            &pacman_stubs,
            "pacman",
            "#!/bin/sh\ncase \"$*\" in\n  *-Qo*) echo \"/usr/bin/bitty is owned by bitty 0.0.27-1\"; exit 0;;\n  *-Si*) exit 1;;\nesac\nexit 1\n",
        );
        write_stub(&pacman_stubs, "yay", "#!/bin/sh\nexit 0\n");
        let detection = detect_with(apt_exe.clone(), vec![pacman_stubs.clone()], &lookup);
        assert_eq!(detection.channel, Channel::Aur);
        assert_eq!(detection.helper.as_deref(), Some("yay"));

        // unknown: nothing matches.
        let unknown = scratch.join("unknown");
        std::fs::create_dir_all(&unknown).expect("unknown dir");
        assert_eq!(
            detect_with(unknown.join("bitty"), vec![unknown.clone()], &lookup).channel,
            Channel::Unknown
        );
    }

    /// A marker that names another directory never claims this binary.
    #[cfg(unix)]
    #[test]
    fn stale_marker_falls_through_to_unknown() {
        let scratch = Scratch::new("stale");
        let marker = Marker {
            channel: "script".to_string(),
            prefix: scratch.join("elsewhere").display().to_string(),
            bin_dir: scratch.join("elsewhere/bin").display().to_string(),
            version: "0.0.27".to_string(),
            binary_sha256: "a".repeat(64),
            installed_at: "2026-11-06T10:00:00Z".to_string(),
        };
        let marker_file = scratch.join("data/bitty/install.json");
        marker.write(&marker_file).expect("write marker");
        let env = env_map(&[("XDG_DATA_HOME", &scratch.join("data").display().to_string())]);
        let lookup = |key: &str| env.get(key).cloned();
        let exe = scratch.join("bin/bitty");
        std::fs::create_dir_all(exe.parent().expect("bin")).expect("bin");
        std::fs::write(&exe, b"x").expect("exe");
        assert_eq!(
            detect_with(exe, vec![scratch.join("stubs")], &lookup).channel,
            Channel::Unknown
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_binary_keeps_the_previous_bytes_and_rejects_foreign_staging() {
        let scratch = Scratch::new("install");
        let bin_dir = scratch.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let binary = bin_dir.join("bitty");
        std::fs::write(&binary, b"old").expect("old binary");
        let prev = prev_path(&binary).expect("prev path");
        let staged = bin_dir.join(".staged");
        std::fs::write(&staged, b"new").expect("staged");
        install_binary(&staged, &binary, &prev).expect("install");
        assert_eq!(std::fs::read(&binary).expect("binary"), b"new");
        assert_eq!(std::fs::read(&prev).expect("prev"), b"old");
        assert!(!staged.exists());

        let foreign = scratch.join("elsewhere/.staged");
        std::fs::create_dir_all(foreign.parent().expect("foreign dir")).expect("foreign dir");
        std::fs::write(&foreign, b"new").expect("foreign staged");
        assert!(install_binary(&foreign, &binary, &prev).is_err());
        assert_eq!(std::fs::read(&binary).expect("binary"), b"new");
    }

    #[test]
    fn marker_parse_requires_supported_schema_version() {
        let marker = Marker {
            channel: "script".to_string(),
            prefix: "/home/user/.local".to_string(),
            bin_dir: "/home/user/.local/bin".to_string(),
            version: "0.0.27".to_string(),
            binary_sha256: "a".repeat(64),
            installed_at: "2026-11-06T10:00:00Z".to_string(),
        };
        let valid = marker.to_json();
        assert_eq!(Marker::parse(&valid), Some(marker));

        let future_schema = valid.replace("\"schema\": 1", "\"schema\": 2");
        assert!(
            Marker::parse(&future_schema).is_none(),
            "future schema must fail closed"
        );

        let string_schema = valid.replace("\"schema\": 1", "\"schema\": \"1\"");
        assert!(
            Marker::parse(&string_schema).is_none(),
            "non-numeric schema must fail closed"
        );

        let missing_schema = valid.replace("  \"schema\": 1,\n", "");
        assert!(
            Marker::parse(&missing_schema).is_none(),
            "missing schema must fail closed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn marker_read_and_write_refuse_symlinks() {
        let scratch = Scratch::new("marker-symlinks");
        let real_marker = scratch.join("real-install.json");
        let marker = Marker {
            channel: "script".to_string(),
            prefix: scratch.join("prefix").display().to_string(),
            bin_dir: scratch.join("prefix/bin").display().to_string(),
            version: "0.0.27".to_string(),
            binary_sha256: "a".repeat(64),
            installed_at: "2026-11-06T10:00:00Z".to_string(),
        };
        std::fs::write(&real_marker, marker.to_json()).expect("write real marker");

        let symlink_marker = scratch.join("symlink-install.json");
        std::os::unix::fs::symlink(&real_marker, &symlink_marker).expect("symlink marker");
        assert!(
            Marker::read(&symlink_marker).is_err(),
            "Marker::read must refuse symlinked install.json"
        );

        let victim = scratch.join("victim.txt");
        std::fs::write(&victim, b"untouched").expect("write victim");
        let symlink_target = scratch.join("data/bitty/install.json");
        std::fs::create_dir_all(symlink_target.parent().expect("parent")).expect("mkdir");
        std::os::unix::fs::symlink(&victim, &symlink_target).expect("symlink target");
        let err = marker
            .write(&symlink_target)
            .expect_err("Marker::write must refuse symlinked target");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&victim).expect("read victim"), b"untouched");

        let real_dir = scratch.join("real-dir");
        std::fs::create_dir_all(&real_dir).expect("mkdir real-dir");
        let symlink_dir = scratch.join("symlink-dir");
        std::os::unix::fs::symlink(&real_dir, &symlink_dir).expect("symlink parent dir");
        let err = marker
            .write(&symlink_dir.join("install.json"))
            .expect_err("Marker::write must refuse symlinked parent directory");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn install_binary_and_rollback_refuse_symlinks_without_clobbering_targets() {
        let scratch = Scratch::new("install-symlinks");
        let bin_dir = scratch.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let binary = bin_dir.join("bitty");
        std::fs::write(&binary, b"old-binary").expect("binary");
        let staged = bin_dir.join(".staged");
        std::fs::write(&staged, b"new-binary").expect("staged");

        // 1. Symlinked `bitty.prev` must be refused without touching the symlink target!
        let victim = scratch.join("victim-file");
        std::fs::write(&victim, b"preserve-me").expect("victim");
        let prev = prev_path(&binary).expect("prev path");
        std::os::unix::fs::symlink(&victim, &prev).expect("symlink prev");
        let err = install_binary(&staged, &binary, &prev)
            .expect_err("install_binary must refuse symlinked bitty.prev");
        assert_eq!(err.code, EXIT_PERM);
        assert_eq!(
            std::fs::read(&victim).expect("victim bytes"),
            b"preserve-me",
            "symlink target must not be clobbered"
        );
        assert_eq!(
            std::fs::read(&binary).expect("binary bytes"),
            b"old-binary",
            "installed binary must remain unchanged"
        );
        std::fs::remove_file(&prev).expect("remove symlink prev");

        // 2. Dangling symlink `bitty.prev` must also be refused without creating the target!
        let dangling_target = scratch.join("dangling-victim");
        std::os::unix::fs::symlink(&dangling_target, &prev).expect("dangling symlink prev");
        let err = install_binary(&staged, &binary, &prev)
            .expect_err("install_binary must refuse dangling symlinked bitty.prev");
        assert_eq!(err.code, EXIT_PERM);
        assert!(
            !dangling_target.exists(),
            "dangling symlink target must not be created"
        );
        std::fs::remove_file(&prev).expect("remove dangling symlink prev");

        // 3. Symlinked `binary` must be refused.
        let symlink_bin = bin_dir.join("bitty-link");
        std::os::unix::fs::symlink(&binary, &symlink_bin).expect("symlink binary");
        let link_prev = prev_path(&symlink_bin).expect("link prev");
        let err = install_binary(&staged, &symlink_bin, &link_prev)
            .expect_err("install_binary must refuse symlinked binary");
        assert_eq!(err.code, EXIT_PERM);

        // 4. Symlinked `staged` must be refused.
        let symlink_staged = bin_dir.join(".staged-link");
        std::os::unix::fs::symlink(&staged, &symlink_staged).expect("symlink staged");
        let err = install_binary(&symlink_staged, &binary, &prev)
            .expect_err("install_binary must refuse symlinked staged");
        assert_eq!(err.code, EXIT_PERM);

        // 5. `rollback_install` must refuse a symlinked `bitty.prev`.
        std::os::unix::fs::symlink(&victim, &prev).expect("symlink prev for rollback");
        let empty_env: HashMap<String, String> = HashMap::new();
        let lookup = |key: &str| empty_env.get(key).cloned();
        let probe = Probe {
            exe: binary.clone(),
            path_dirs: Vec::new(),
            env: &lookup,
        };
        let detection = Detection {
            channel: Channel::Script,
            evidence: "test".to_string(),
            location: Some(Location::for_binary(binary.clone())),
            helper: None,
        };
        let err = rollback_install(&probe, &detection, false)
            .expect_err("rollback_install must refuse symlinked backup");
        assert_eq!(err.code, EXIT_PERM);
    }

    #[cfg(unix)]
    #[test]
    fn self_update_and_rollback_refuse_symlinked_install_paths() {
        let scratch = Scratch::new("self-update-symlinks");
        let empty_env: HashMap<String, String> = HashMap::new();
        let lookup = |key: &str| empty_env.get(key).cloned();

        // 1. `self_update` must refuse a symlinked install directory before
        //    fetching anything, so nothing is ever written into the link
        //    target's directory.
        let real_bin = scratch.join("real-bin");
        std::fs::create_dir_all(&real_bin).expect("real bin");
        let link_bin = scratch.join("link-bin");
        std::os::unix::fs::symlink(&real_bin, &link_bin).expect("symlink bin dir");
        let binary = link_bin.join("bitty");
        let probe = Probe {
            exe: binary.clone(),
            path_dirs: Vec::new(),
            env: &lookup,
        };
        let detection = Detection {
            channel: Channel::Script,
            evidence: "test".to_string(),
            location: Some(Location::for_binary(binary)),
            helper: None,
        };
        let running = Semver::parse("1.0.0").expect("running version");
        let latest = Semver::parse("2.0.0").expect("latest version");
        let err = self_update(
            &probe,
            &detection,
            "https://cdn.invalid",
            "v2.0.0",
            running,
            latest,
            false,
        )
        .expect_err("self_update must refuse symlinked bin dir");
        assert_eq!(err.code, EXIT_PERM);
        assert!(
            err.message.contains("symlink install directory"),
            "{}",
            err.message
        );
        assert_eq!(
            std::fs::read_dir(&real_bin).expect("read real bin").count(),
            0,
            "nothing may be written into the real install directory"
        );

        // 2. `rollback_install` must refuse a symlinked current binary; the
        //    backup stays in place and the link target keeps its bytes.
        let rollback_bin = scratch.join("rollback-bin");
        std::fs::create_dir_all(&rollback_bin).expect("rollback bin");
        let victim = scratch.join("victim-binary");
        std::fs::write(&victim, b"victim-binary-bytes").expect("write victim");
        let linked_binary = rollback_bin.join("bitty");
        std::os::unix::fs::symlink(&victim, &linked_binary).expect("symlink binary");
        let prev = rollback_bin.join("bitty.prev");
        std::fs::write(&prev, b"#!/bin/sh\nprintf 'bitty 0.0.1 (mut test)\\n'\n")
            .expect("write backup");
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&prev, std::fs::Permissions::from_mode(0o755))
                .expect("chmod backup");
        }
        let detection = Detection {
            channel: Channel::Script,
            evidence: "test".to_string(),
            location: Some(Location::for_binary(linked_binary.clone())),
            helper: None,
        };
        let err = rollback_install(&probe, &detection, false)
            .expect_err("rollback_install must refuse symlinked binary");
        assert_eq!(err.code, EXIT_PERM);
        assert!(err.message.contains("symlink binary"), "{}", err.message);
        assert_eq!(
            std::fs::read(&victim).expect("victim bytes"),
            b"victim-binary-bytes",
            "the symlink target must not be replaced"
        );
        assert!(prev.exists(), "the backup must not be consumed");
        assert!(
            std::fs::symlink_metadata(&linked_binary)
                .expect("stat binary")
                .file_type()
                .is_symlink(),
            "the symlink must still be there"
        );
    }

    #[test]
    fn windows_which_in_resolves_via_pathext_and_skips_extensionless() {
        // Case-insensitive filesystems (NTFS, APFS) match `scoop.CMD` against
        // on-disk `scoop.cmd` and echo the probed extension casing back, while
        // case-sensitive filesystems (ext4, btrfs) fall back to lowercase.
        fn assert_win_match(actual: Option<PathBuf>, expected: &Path) {
            let actual = actual.expect("expected matching Windows executable");
            assert_eq!(
                actual.parent(),
                expected.parent(),
                "expected parent {:?}, got {:?}",
                expected.parent(),
                actual.parent()
            );
            let actual_name = actual
                .file_name()
                .and_then(|name| name.to_str())
                .expect("actual file name");
            let expected_name = expected
                .file_name()
                .and_then(|name| name.to_str())
                .expect("expected file name");
            assert!(
                actual_name.eq_ignore_ascii_case(expected_name),
                "expected {expected:?}, got {actual:?}"
            );
        }

        let scratch = Scratch::new("win-pathext");
        let shims = scratch.join("shims");
        std::fs::create_dir_all(&shims).expect("shims dir");

        // Extensionless POSIX shim alone must never match under Windows PATHEXT.
        let posix_scoop = shims.join("scoop");
        std::fs::write(&posix_scoop, b"#!/bin/sh\nexit 0\n").expect("write posix scoop");
        assert_eq!(
            which_in_platform("scoop", std::slice::from_ref(&shims), None, true),
            None
        );

        // Coexistence of extensionless `scoop` and `scoop.cmd`: resolves `scoop.cmd`.
        let scoop_cmd = shims.join("scoop.cmd");
        std::fs::write(&scoop_cmd, b"@echo off\r\n").expect("write scoop.cmd");
        assert_win_match(
            which_in_platform("scoop", std::slice::from_ref(&shims), None, true),
            &scoop_cmd,
        );

        // Explicit PATHEXT order is honored (`.CMD` before `.EXE`, bare names allowed).
        let scoop_exe = shims.join("scoop.exe");
        std::fs::write(&scoop_exe, b"exe").expect("write scoop.exe");
        assert_win_match(
            which_in_platform("scoop", std::slice::from_ref(&shims), None, true),
            &scoop_exe,
        );
        assert_win_match(
            which_in_platform(
                "scoop",
                std::slice::from_ref(&shims),
                Some(" ; cmd ; exe ; "),
                true,
            ),
            &scoop_cmd,
        );

        // Bare dot entries (`"."`, `" . "`, `".."`) are ignored so `scoop.`
        // never normalizes to extensionless `scoop` on NTFS.
        assert_eq!(parse_pathext(Some(".; . ;..")), parse_pathext(None));
        assert_win_match(
            which_in_platform(
                "scoop",
                std::slice::from_ref(&shims),
                Some(".; . ;.."),
                true,
            ),
            &scoop_exe,
        );

        // Empty/delimiter-only PATHEXT falls back to default `.COM;.EXE;.BAT;.CMD`.
        assert_win_match(
            which_in_platform("scoop", std::slice::from_ref(&shims), Some(";;;"), true),
            &scoop_exe,
        );

        // Existing non-PATHEXT extension is preserved (appended, never replaced).
        let dotted_replaced = shims.join("my.cmd");
        let dotted_appended = shims.join("my.tool.cmd");
        std::fs::write(&dotted_replaced, b"@echo off\r\n").expect("write my.cmd");
        std::fs::write(&dotted_appended, b"@echo off\r\n").expect("write my.tool.cmd");
        assert_win_match(
            which_in_platform("my.tool", std::slice::from_ref(&shims), Some(".CMD"), true),
            &dotted_appended,
        );

        // Passing an explicit PATHEXT extension matches directly.
        assert_eq!(
            which_in_platform(
                "scoop.cmd",
                std::slice::from_ref(&shims),
                Some(".EXE;.CMD"),
                true
            ),
            Some(scoop_cmd.clone())
        );

        // Interpreter-only scripts (e.g. `.ps1`) are skipped in favor of
        // directly spawnable shims and rejected even when named explicitly.
        let scoop_ps1 = shims.join("scoop.ps1");
        std::fs::write(&scoop_ps1, b"Write-Output ok\r\n").expect("write scoop.ps1");
        assert_win_match(
            which_in_platform(
                "scoop",
                std::slice::from_ref(&shims),
                Some(".PS1;.CMD"),
                true,
            ),
            &scoop_cmd,
        );
        assert_eq!(
            which_in_platform(
                "scoop.ps1",
                std::slice::from_ref(&shims),
                Some(".PS1;.CMD"),
                true,
            ),
            None
        );

        let ps1_only = scratch.join("ps1-only");
        std::fs::create_dir_all(&ps1_only).expect("ps1-only dir");
        std::fs::write(ps1_only.join("scoop.ps1"), b"Write-Output ok\r\n")
            .expect("write ps1-only scoop.ps1");
        assert_eq!(
            which_in_platform("scoop", std::slice::from_ref(&ps1_only), Some(".PS1"), true),
            None
        );

        // `.exe` fallback still applies when `PATHEXT` omits `.EXE`.
        let exe_only = scratch.join("exe-only");
        std::fs::create_dir_all(&exe_only).expect("exe-only dir");
        let fallback_exe = exe_only.join("scoop.exe");
        std::fs::write(&fallback_exe, b"exe").expect("write fallback scoop.exe");
        assert_win_match(
            which_in_platform("scoop", std::slice::from_ref(&exe_only), Some(".CMD"), true),
            &fallback_exe,
        );
    }

    #[test]
    fn delegated_argv_invokes_resolved_scoop_shim_directly() {
        let cmd_shim = Path::new("scoop.cmd");
        assert_eq!(
            Channel::Scoop.delegated_argv(None, Some(cmd_shim)),
            Some(vec!["scoop.cmd".into(), "update".into(), "bitty".into()])
        );

        let bat_shim = Path::new("SCOOP.BAT");
        assert_eq!(
            Channel::Scoop.delegated_argv(None, Some(bat_shim)),
            Some(vec!["SCOOP.BAT".into(), "update".into(), "bitty".into()])
        );

        let exe_shim = Path::new("scoop.exe");
        assert_eq!(
            Channel::Scoop.delegated_argv(None, Some(exe_shim)),
            Some(vec!["scoop.exe".into(), "update".into(), "bitty".into()])
        );

        // Unix (no Windows shim override) falls back to bare `scoop`.
        assert_eq!(
            Channel::Scoop.delegated_argv(None, None),
            Some(vec!["scoop".into(), "update".into(), "bitty".into()])
        );
    }

    fn sha256_bytes_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for index in 0..digest.len() {
            use std::fmt::Write as _;
            let _ = write!(hex, "{:02x}", digest[index]);
        }
        hex
    }

    fn count_retired_files(bin_dir: &Path) -> usize {
        std::fs::read_dir(bin_dir)
            .expect("read bin dir")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry.file_name().to_str().is_some_and(|name| {
                    name.starts_with(RETIRED_PREFIX) && name.ends_with(RETIRED_SUFFIX)
                })
            })
            .count()
    }

    fn assert_no_staged_files(bin_dir: &Path) {
        for entry in std::fs::read_dir(bin_dir).expect("read bin dir") {
            let name = entry.expect("dir entry").file_name();
            assert!(
                !name.to_string_lossy().starts_with(".bitty-upgrade."),
                "staged file leaked: {name:?}"
            );
        }
    }

    #[test]
    fn windows_asset_and_companion_names_carry_exe_suffixes() {
        for triple in ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"] {
            assert_eq!(
                asset_name_for_triple(Channel::Script, triple),
                format!("bitty-{triple}.exe")
            );
            assert_eq!(
                companion_asset_name_for_triple(Channel::Script, triple),
                Some(format!("bitty-com-{triple}.exe"))
            );
        }
        for triple in [
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-gnu",
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
        ] {
            assert_eq!(
                asset_name_for_triple(Channel::Script, triple),
                format!("bitty-{triple}")
            );
            assert_eq!(
                companion_asset_name_for_triple(Channel::Script, triple),
                None
            );
        }
        assert_eq!(
            asset_name_for_triple(Channel::AppImage, "x86_64-unknown-linux-gnu"),
            "bitty-x86_64-unknown-linux-gnu.AppImage"
        );
        assert_eq!(
            companion_asset_name_for_triple(Channel::AppImage, "x86_64-unknown-linux-gnu"),
            None
        );
    }

    #[test]
    fn rename_aside_retires_locked_backup_and_sweeps_stale_retired_files() {
        let scratch = Scratch::new("rename-aside-state-machine");
        let bin_dir = scratch.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");

        let binary = bin_dir.join("bitty.exe");
        let prev = prev_path(&binary).expect("prev path");
        std::fs::write(&binary, b"v2-running").expect("write v2");
        std::fs::write(&prev, b"v1-still-running").expect("write locked v1 prev");

        let staged = staged_path(&bin_dir);
        std::fs::write(&staged, b"v3-staged").expect("write v3 staged");

        // Simulate Windows sharing violation when removing an executing `.prev`:
        // `swap_rename_aside_with` must retire `prev` to `.bitty-retired.*.old`,
        // move `binary -> prev`, and promote `staged -> binary`.
        let mut locked_remove = |_path: &Path| -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated sharing violation on running executable",
            ))
        };
        let had_prev = swap_rename_aside_with(&staged, &binary, &prev, true, &mut locked_remove)
            .expect("rename-aside swap succeeds while prev is locked");
        assert!(had_prev);
        assert_eq!(std::fs::read(&binary).expect("read v3"), b"v3-staged");
        assert_eq!(std::fs::read(&prev).expect("read v2 prev"), b"v2-running");
        assert!(!staged.exists());
        assert_eq!(
            count_retired_files(&bin_dir),
            1,
            "locked prev must be retired to .bitty-retired.*.old"
        );

        // Unrelated files and directories matching the retired pattern must
        // survive `sweep_retired_files`; regular retired files are removed.
        let keep_file = bin_dir.join("bitty.ico");
        std::fs::write(&keep_file, b"icon").expect("write icon");
        let retired_dir = bin_dir.join(".bitty-retired.dir.0.old");
        std::fs::create_dir_all(&retired_dir).expect("create retired-shaped dir");

        sweep_retired_files(&bin_dir);
        assert_eq!(count_retired_files(&bin_dir), 1, "dir stays, file gone");
        assert!(retired_dir.is_dir());
        assert!(keep_file.is_file());
    }

    #[test]
    fn windows_self_update_dry_run_exits_zero_and_touches_nothing() {
        let scratch = Scratch::new("win-dry-run");
        let bin_dir = scratch.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let exe = bin_dir.join("bitty.exe");
        let com = bin_dir.join("bitty.com");
        std::fs::write(&exe, b"old-exe").expect("write old exe");
        std::fs::write(&com, b"old-com").expect("write old com");

        let detection = Detection {
            channel: Channel::Script,
            evidence: "test".to_string(),
            location: Some(Location::for_binary(exe.clone())),
            helper: None,
        };
        let empty_env: HashMap<String, String> = HashMap::new();
        let lookup = |key: &str| empty_env.get(key).cloned();
        let running = Semver::parse("0.0.49").expect("running");
        let latest = Semver::parse("0.0.50").expect("latest");

        let code = self_update_with(
            &lookup,
            &detection,
            "https://cdn.bitty.run",
            "v0.0.50",
            running,
            latest,
            true,
            "x86_64-pc-windows-msvc",
            true,
            || panic!("dry-run must never fetch SHA256SUMS"),
            |_url, _dest| panic!("dry-run must never download assets"),
            |_path| panic!("dry-run must never probe versions"),
            |_path| panic!("dry-run must never remove files"),
        )
        .expect("Windows --dry-run must succeed with EXIT_OK");
        assert_eq!(code, EXIT_OK);
        assert_eq!(std::fs::read(&exe).expect("exe untouched"), b"old-exe");
        assert_eq!(std::fs::read(&com).expect("com untouched"), b"old-com");
        assert!(!bin_dir.join("bitty.exe.prev").exists());
        assert!(!bin_dir.join("bitty.com.prev").exists());
    }

    #[test]
    fn windows_self_update_swaps_both_binaries_and_rolls_back_cleanly_on_failures() {
        let scratch = Scratch::new("win-self-update");
        let bin_dir = scratch.join("prefix/bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let data_dir = scratch.join("data");
        let exe = bin_dir.join("bitty.exe");
        let com = bin_dir.join("bitty.com");
        let exe_prev = bin_dir.join("bitty.exe.prev");
        let com_prev = bin_dir.join("bitty.com.prev");

        let old_exe_bytes = b"exe-0.0.49".to_vec();
        let old_com_bytes = b"com-0.0.49".to_vec();
        std::fs::write(&exe, &old_exe_bytes).expect("write exe");
        std::fs::write(&com, &old_com_bytes).expect("write com");

        let marker_file = data_dir.join("bitty").join("install.json");
        let initial_marker = Marker {
            channel: "script".to_string(),
            prefix: scratch.join("prefix").display().to_string(),
            bin_dir: bin_dir.display().to_string(),
            version: "0.0.49".to_string(),
            binary_sha256: sha256_bytes_hex(&old_exe_bytes),
            installed_at: "2026-12-01T00:00:00Z".to_string(),
        };
        initial_marker.write(&marker_file).expect("write marker");

        let env = env_map(&[
            ("XDG_DATA_HOME", &data_dir.display().to_string()),
            ("LOCALAPPDATA", &data_dir.display().to_string()),
        ]);
        let lookup = |key: &str| env.get(key).cloned();
        let detection = Detection {
            channel: Channel::Script,
            evidence: "test".to_string(),
            location: Some(Location::for_binary(exe.clone())),
            helper: None,
        };
        let running = Semver::parse("0.0.49").expect("running");
        let latest = Semver::parse("0.0.50").expect("latest");
        let triple = "x86_64-pc-windows-msvc";
        let exe_asset = "bitty-x86_64-pc-windows-msvc.exe";
        let com_asset = "bitty-com-x86_64-pc-windows-msvc.exe";
        let new_exe_bytes = b"exe-0.0.50".to_vec();
        let new_com_bytes = b"com-0.0.50".to_vec();
        let new_exe_sha = sha256_bytes_hex(&new_exe_bytes);
        let new_com_sha = sha256_bytes_hex(&new_com_bytes);

        // 1. Missing companion digest in SHA256SUMS fails closed BEFORE any download.
        let err = self_update_with(
            &lookup,
            &detection,
            "https://cdn.bitty.run",
            "v0.0.50",
            running,
            latest,
            false,
            triple,
            true,
            || Ok(format!("{new_exe_sha}  {exe_asset}\n")),
            |_url, _dest| panic!("must fail closed before downloading when companion sum missing"),
            |_path| unreachable!(),
            |path| std::fs::remove_file(path),
        )
        .expect_err("missing companion SHA256SUMS entry must fail closed");
        assert_eq!(err.code, EXIT_GENERIC);
        assert!(err.message.contains(com_asset), "{}", err.message);
        assert_eq!(std::fs::read(&exe).expect("exe"), old_exe_bytes);
        assert_eq!(std::fs::read(&com).expect("com"), old_com_bytes);

        // 2. Checksum mismatch on companion cleans up BOTH staged files and leaves
        //    installed binaries untouched.
        let full_sums = format!("{new_exe_sha}  {exe_asset}\n{new_com_sha}  {com_asset}\n");
        let err = self_update_with(
            &lookup,
            &detection,
            "https://cdn.bitty.run",
            "v0.0.50",
            running,
            latest,
            false,
            triple,
            true,
            || Ok(full_sums.clone()),
            |url, dest| {
                if url.ends_with(exe_asset) {
                    std::fs::write(dest, &new_exe_bytes).expect("stage exe");
                } else {
                    std::fs::write(dest, b"corrupted-com").expect("stage bad com");
                }
                Ok(())
            },
            |_path| unreachable!(),
            |path| std::fs::remove_file(path),
        )
        .expect_err("companion checksum mismatch must fail closed");
        assert_eq!(err.code, EXIT_GENERIC);
        assert!(err.message.contains("checksum mismatch"), "{}", err.message);
        assert_no_staged_files(&bin_dir);
        assert_eq!(std::fs::read(&exe).expect("exe"), old_exe_bytes);
        assert_eq!(std::fs::read(&com).expect("com"), old_com_bytes);
        assert!(!exe_prev.exists());
        assert!(!com_prev.exists());

        // 3. Post-swap `--version` smoke failure rolls back BOTH `bitty.exe` and
        //    `bitty.com` cleanly even when `remove_file` fails with sharing violation.
        let err = self_update_with(
            &lookup,
            &detection,
            "https://cdn.bitty.run",
            "v0.0.50",
            running,
            latest,
            false,
            triple,
            true,
            || Ok(full_sums.clone()),
            |url, dest| {
                if url.ends_with(exe_asset) {
                    std::fs::write(dest, &new_exe_bytes).expect("stage exe");
                } else {
                    std::fs::write(dest, &new_com_bytes).expect("stage com");
                }
                Ok(())
            },
            |path| {
                if path == com {
                    Err(Failure::new(EXIT_GENERIC, "companion smoke failed"))
                } else {
                    Ok(latest)
                }
            },
            |_path| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated AV lock",
                ))
            },
        )
        .expect_err("failed companion smoke must roll back both binaries");
        assert_eq!(err.code, EXIT_GENERIC);
        assert!(err.message.contains("rolled back"), "{}", err.message);
        assert_eq!(std::fs::read(&exe).expect("exe restored"), old_exe_bytes);
        assert_eq!(std::fs::read(&com).expect("com restored"), old_com_bytes);
        assert!(!exe_prev.exists());
        assert!(!com_prev.exists());
        assert_eq!(
            Marker::read(&marker_file).expect("marker").version,
            "0.0.49"
        );

        // 4. Happy-path upgrade sweeps earlier retired files, swaps both binaries
        //    via rename-aside, probes both, and refreshes `install.json`.
        let code = self_update_with(
            &lookup,
            &detection,
            "https://cdn.bitty.run",
            "v0.0.50",
            running,
            latest,
            false,
            triple,
            true,
            || Ok(full_sums.clone()),
            |url, dest| {
                if url.ends_with(exe_asset) {
                    std::fs::write(dest, &new_exe_bytes).expect("stage exe");
                } else {
                    std::fs::write(dest, &new_com_bytes).expect("stage com");
                }
                Ok(())
            },
            |_path| Ok(latest),
            |path| std::fs::remove_file(path),
        )
        .expect("Windows self_update succeeds");
        assert_eq!(code, EXIT_OK);
        assert_no_staged_files(&bin_dir);
        assert_eq!(count_retired_files(&bin_dir), 0, "retired files swept");
        assert_eq!(std::fs::read(&exe).expect("new exe"), new_exe_bytes);
        assert_eq!(std::fs::read(&com).expect("new com"), new_com_bytes);
        assert_eq!(std::fs::read(&exe_prev).expect("exe.prev"), old_exe_bytes);
        assert_eq!(std::fs::read(&com_prev).expect("com.prev"), old_com_bytes);
        let refreshed = Marker::read(&marker_file).expect("refreshed marker");
        assert_eq!(refreshed.version, "0.0.50");
        assert_eq!(refreshed.binary_sha256, new_exe_sha);

        // 5. `--rollback --dry-run` exits 0 without consuming `.prev` backups.
        let code = rollback_install_with(
            &lookup,
            &detection,
            true,
            true,
            |path| {
                assert_eq!(path, exe_prev);
                Ok(running)
            },
            |_path| panic!("dry-run rollback must not remove files"),
        )
        .expect("Windows rollback dry-run succeeds");
        assert_eq!(code, EXIT_OK);
        assert_eq!(std::fs::read(&exe).expect("exe"), new_exe_bytes);
        assert_eq!(std::fs::read(&com).expect("com"), new_com_bytes);
        assert!(exe_prev.exists());
        assert!(com_prev.exists());

        // 6. Live `--rollback` while both `bitty.exe` and `bitty.com` are running
        //    (`remove_file` fails with PermissionDenied): retires both running
        //    binaries to `.bitty-retired.*.old`, restores `.prev`, and updates
        //    `install.json`.
        let code = rollback_install_with(
            &lookup,
            &detection,
            false,
            true,
            |path| {
                assert_eq!(path, exe_prev);
                Ok(running)
            },
            |_path| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "running binary cannot be unlinked on Windows",
                ))
            },
        )
        .expect("Windows live rollback succeeds while running");
        assert_eq!(code, EXIT_OK);
        assert_eq!(std::fs::read(&exe).expect("restored exe"), old_exe_bytes);
        assert_eq!(std::fs::read(&com).expect("restored com"), old_com_bytes);
        assert!(!exe_prev.exists());
        assert!(!com_prev.exists());
        assert_eq!(
            count_retired_files(&bin_dir),
            2,
            "both running binaries moved to retired slots"
        );
        let rolled_back_marker = Marker::read(&marker_file).expect("rolled back marker");
        assert_eq!(rolled_back_marker.version, "0.0.49");
        assert_eq!(
            rolled_back_marker.binary_sha256,
            sha256_bytes_hex(&old_exe_bytes)
        );

        // Once the processes exit, `sweep_retired_files` cleans both retired slots.
        sweep_retired_files(&bin_dir);
        assert_eq!(count_retired_files(&bin_dir), 0);
    }

    #[test]
    fn windows_self_update_repairs_missing_companion_and_cleans_up_if_smoke_fails() {
        let scratch = Scratch::new("win-missing-com");
        let bin_dir = scratch.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let exe = bin_dir.join("bitty.exe");
        let com = bin_dir.join("bitty.com");
        std::fs::write(&exe, b"exe-v1").expect("write exe");

        let empty_env: HashMap<String, String> = HashMap::new();
        let lookup = |key: &str| empty_env.get(key).cloned();
        let detection = Detection {
            channel: Channel::Script,
            evidence: "test".to_string(),
            location: Some(Location::for_binary(exe.clone())),
            helper: None,
        };
        let running = Semver::parse("0.0.49").expect("running");
        let latest = Semver::parse("0.0.50").expect("latest");
        let triple = "aarch64-pc-windows-msvc";
        let exe_asset = "bitty-aarch64-pc-windows-msvc.exe";
        let com_asset = "bitty-com-aarch64-pc-windows-msvc.exe";
        let new_exe = b"exe-v2";
        let new_com = b"com-v2";
        let sums = format!(
            "{}  {exe_asset}\n{}  {com_asset}\n",
            sha256_bytes_hex(new_exe),
            sha256_bytes_hex(new_com)
        );

        // Smoke failure when `bitty.com` did not previously exist must remove the
        // newly installed `bitty.com` and restore `bitty.exe`.
        let err = self_update_with(
            &lookup,
            &detection,
            "https://cdn.bitty.run",
            "v0.0.50",
            running,
            latest,
            false,
            triple,
            true,
            || Ok(sums.clone()),
            |url, dest| {
                if url.ends_with(exe_asset) {
                    std::fs::write(dest, new_exe).expect("stage exe");
                } else {
                    std::fs::write(dest, new_com).expect("stage com");
                }
                Ok(())
            },
            |_path| Err(Failure::new(EXIT_GENERIC, "bad smoke")),
            |path| std::fs::remove_file(path),
        )
        .expect_err("smoke failure");
        assert!(err.message.contains("rolled back"));
        assert_eq!(std::fs::read(&exe).expect("exe"), b"exe-v1");
        assert!(
            !com.exists(),
            "newly added bitty.com must be removed on rollback"
        );
        assert!(!bin_dir.join("bitty.com.prev").exists());

        // Subsequent clean upgrade installs `bitty.com` without fabricating `bitty.com.prev`.
        let code = self_update_with(
            &lookup,
            &detection,
            "https://cdn.bitty.run",
            "v0.0.50",
            running,
            latest,
            false,
            triple,
            true,
            || Ok(sums),
            |url, dest| {
                if url.ends_with(exe_asset) {
                    std::fs::write(dest, new_exe).expect("stage exe");
                } else {
                    std::fs::write(dest, new_com).expect("stage com");
                }
                Ok(())
            },
            |_path| Ok(latest),
            |path| std::fs::remove_file(path),
        )
        .expect("repair upgrade succeeds");
        assert_eq!(code, EXIT_OK);
        assert_eq!(std::fs::read(&exe).expect("exe"), new_exe);
        assert_eq!(std::fs::read(&com).expect("com"), new_com);
        assert_eq!(
            std::fs::read(bin_dir.join("bitty.exe.prev")).expect("exe.prev"),
            b"exe-v1"
        );
        assert!(!bin_dir.join("bitty.com.prev").exists());
    }

    /// Real NTFS `SEC_IMAGE` test on Windows CI: spawns genuine running PE
    /// processes at `bitty.exe` and `bitty.exe.prev` and proves rename-aside
    /// upgrade and rollback succeed while both executables are actively mapped
    /// by the Windows kernel.
    #[cfg(windows)]
    #[test]
    fn windows_ntfs_replaces_and_rolls_back_actively_executing_pe_binaries() {
        let system_root = std::env::var_os("SystemRoot").expect("SystemRoot on Windows");
        let ping_src = PathBuf::from(system_root).join("System32").join("PING.EXE");
        if !ping_src.is_file() {
            return;
        }
        let scratch = Scratch::new("ntfs-live-pe");
        let bin_dir = scratch.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let live_exe = bin_dir.join("bitty.exe");
        let prev_exe = bin_dir.join("bitty.exe.prev");
        std::fs::copy(&ping_src, &live_exe).expect("copy v2 live exe");
        std::fs::copy(&ping_src, &prev_exe).expect("copy v1 prev exe");

        let mut child_v1 = Command::new(&prev_exe)
            .args(["-n", "60", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn running prev exe");
        let mut child_v2 = Command::new(&live_exe)
            .args(["-n", "60", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn running live exe");

        let result = std::panic::catch_unwind(|| {
            // Confirm Windows actually blocks direct deletion of the running PE.
            assert!(
                std::fs::remove_file(&live_exe).is_err(),
                "NTFS must block direct deletion of an executing PE image"
            );

            let staged = staged_path(&bin_dir);
            std::fs::write(&staged, b"v3-payload").expect("write staged v3");
            let had_prev =
                swap_rename_aside_with(&staged, &live_exe, &prev_exe, true, &mut |path| {
                    std::fs::remove_file(path)
                })
                .expect("rename-aside swap must succeed while both live and prev are executing");
            assert!(had_prev);
            assert_eq!(std::fs::read(&live_exe).expect("read v3"), b"v3-payload");
            assert!(prev_exe.is_file(), "running v2 now occupies bitty.exe.prev");
            assert_eq!(
                count_retired_files(&bin_dir),
                1,
                "running v1 was retired to .bitty-retired.*.old"
            );

            // Rollback while `prev_exe` (v2) is still executing promotes it back
            // to `bitty.exe` cleanly.
            let retired_v3 =
                restore_from_prev_step(&live_exe, &prev_exe).expect("restore running prev_exe");
            if let Some(ret) = retired_v3 {
                let _ = std::fs::remove_file(ret);
            }
            assert!(live_exe.is_file());
            assert!(!prev_exe.exists());
        });

        let _ = child_v1.kill();
        let _ = child_v1.wait();
        let _ = child_v2.kill();
        let _ = child_v2.wait();

        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }

        sweep_retired_files(&bin_dir);
        assert_eq!(count_retired_files(&bin_dir), 0);
    }
}
