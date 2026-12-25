//! Direct, non-shell URL launching.
//!
//! W-145 reduction (CTX-0938, Issue #1623): the crate-private dead-code spawn
//! seed (`open_url` / `open_file_url` / `spawn_url_handler`) is removed. The
//! live spawn site is `Runtime::spawn_validated_url` in `bitty-runtime`
//! (`UrlOpener` / `SystemUrlOpener`); validation below stays untouched in Core.

use crate::error::PlatformError;

/// Maximum URI length accepted by the platform boundary.
pub const URL_MAX_LEN: usize = 4096;

/// An URI which has passed the platform URL policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedUrl(String);

impl ValidatedUrl {
    /// Returns the original URI without normalization.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validates a URI before it can reach an OS URL handler.
pub fn validate_url(uri: &str) -> Result<ValidatedUrl, PlatformError> {
    let Some(end) = uri.find(':') else {
        return Err(PlatformError::InvalidUrl);
    };
    if &uri[..end] == "file" {
        return Err(PlatformError::InvalidUrl);
    }
    validate_uri_common(uri, &uri[..end])
}

fn validate_uri_common(uri: &str, scheme: &str) -> Result<ValidatedUrl, PlatformError> {
    if uri.is_empty() || uri.len() > URL_MAX_LEN || !uri.is_ascii() {
        return Err(PlatformError::InvalidUrl);
    }
    if uri
        .chars()
        .any(|ch| ch.is_ascii_control() || ch.is_ascii_whitespace())
    {
        return Err(PlatformError::InvalidUrl);
    }
    match scheme {
        "http" | "https" => {
            let Some(rest) = uri[scheme.len()..].strip_prefix("://") else {
                return Err(PlatformError::InvalidUrl);
            };
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            if authority.is_empty() || authority.starts_with('-') {
                return Err(PlatformError::InvalidUrl);
            }
        }
        "mailto" => {
            let rest = &uri[scheme.len() + 1..];
            if rest.is_empty() || rest.starts_with('-') {
                return Err(PlatformError::InvalidUrl);
            }
        }
        "file" => {
            if !uri.starts_with("file:///") {
                return Err(PlatformError::InvalidUrl);
            }
        }
        _ => return Err(PlatformError::InvalidUrl),
    }
    let forbidden = |byte| {
        matches!(
            byte,
            b'\'' | b'"' | b'`' | b';' | b'|' | b'<' | b'>' | b'$' | b'\\'
        )
    };
    let bytes = uri.as_bytes();
    let mut i = scheme.len() + 1;
    while i < bytes.len() {
        if forbidden(bytes[i]) {
            return Err(PlatformError::InvalidUrl);
        }
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return Err(PlatformError::InvalidUrl);
            }
            let decoded = u8::from_str_radix(&uri[i + 1..i + 3], 16).unwrap_or(0);
            if decoded.is_ascii_control() || forbidden(decoded) {
                return Err(PlatformError::InvalidUrl);
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    Ok(ValidatedUrl(uri.to_owned()))
}

/// Validates an authority-free local file URI for activation.
pub fn validate_file_url(uri: &str) -> Result<ValidatedUrl, PlatformError> {
    if !uri.starts_with("file:///") || !is_local_file_url(uri) {
        Err(PlatformError::InvalidUrl)
    } else {
        validate_uri_common(uri, "file")
    }
}

/// Accept only the local, authority-free form `file:///absolute/path`.
/// Remote authorities and encoded separators/traversal are rejected because
/// this boundary does not canonicalize paths or establish a filesystem sandbox.
fn is_local_file_url(uri: &str) -> bool {
    let Some(path) = uri.strip_prefix("file:///") else {
        return false;
    };
    let raw_path = path.split(['?', '#']).next().unwrap_or("");
    if raw_path.is_empty() || raw_path.split('/').any(|segment| segment == "..") {
        return false;
    }
    !uri.as_bytes().windows(3).any(|window| {
        window[0] == b'%'
            && matches!(
                [
                    window[1].to_ascii_lowercase(),
                    window[2].to_ascii_lowercase()
                ],
                [b'2', b'e'] | [b'2', b'f'] | [b'5', b'c']
            )
    })
}

#[allow(dead_code)]
fn handler_available(program: &str) -> bool {
    std::path::Path::new(program).is_file()
}

#[cfg(any(target_os = "windows", test))]
fn windows_explorer_from_system_root(
    system_root: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    let root = system_root?.to_str()?;
    let bytes = root.as_bytes();
    // Require a local drive-rooted absolute path (e.g. `D:\WinRoot`);
    // reject empty, relative, drive-relative (`D:foo`), root-relative
    // (`\WinRoot`), UNC (`\\server\share`), control bytes, and `..` segments.
    let has_drive_root = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    if !has_drive_root
        || bytes.iter().any(u8::is_ascii_control)
        || root.split(['\\', '/']).any(|seg| seg == "..")
    {
        return None;
    }
    let trimmed = root.trim_end_matches(['\\', '/']);
    Some(std::path::PathBuf::from(format!(r"{trimmed}\explorer.exe")))
}

#[allow(dead_code)]
fn url_handler() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "windows")]
    {
        windows_explorer_from_system_root(std::env::var_os("SystemRoot").as_deref())
    }
    #[cfg(target_os = "macos")]
    {
        Some(std::path::PathBuf::from("/usr/bin/open"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        // `gio` is a native binary, unlike the PATH-resolved xdg-open script.
        Some(std::path::PathBuf::from("/usr/bin/gio"))
    }
}

#[allow(dead_code)]
fn url_dispatch() -> Option<(std::path::PathBuf, Option<&'static str>)> {
    let handler = url_handler()?;
    if cfg!(target_os = "linux") {
        Some((handler, Some("open")))
    } else {
        Some((handler, None))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::handler_available;
    use super::{
        is_local_file_url, url_dispatch, url_handler, validate_file_url, validate_url,
        windows_explorer_from_system_root,
    };
    use std::ffi::OsStr;
    use std::path::PathBuf;

    #[test]
    fn adversarial_uri_corpus_is_rejected() {
        for uri in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "java%73cript:alert(1)",
            "https://example.test/%3Btouch%20/tmp/x",
            "https://example.test;touch /tmp/x",
            "https://example.test/`id`",
            "https://example.test/$(id)",
            "https://example.test/$HOME",
            "https://example.test/\\x",
            "https://example.test/\nnext",
            "file:///tmp/a|b",
            "file://attacker/share",
            "file://server/share",
            "file://%2Ftmp/share",
            "https://example.test/%",
        ] {
            assert!(validate_url(uri).is_err(), "accepted hostile URI: {uri:?}");
        }
    }

    #[test]
    fn supported_uri_corpus_is_accepted() {
        for uri in [
            "https://example.test/path?q=a%20b",
            "https://example.test/search?a=1&b=2#section!(paren)",
            "http://127.0.0.1:8080/",
            "mailto:user@example.test",
        ] {
            assert!(validate_url(uri).is_ok(), "rejected supported URI: {uri:?}");
        }
    }

    #[test]
    fn handler_is_an_absolute_native_executable() {
        if cfg!(target_os = "windows") {
            let expected =
                windows_explorer_from_system_root(std::env::var_os("SystemRoot").as_deref());
            assert_eq!(url_handler(), expected);
            if let Some(handler) = expected {
                let display = handler.to_string_lossy();
                assert!(display.ends_with(r"\explorer.exe"));
                assert!(!display.to_ascii_lowercase().contains("system32"));
            }
        } else {
            let handler = url_handler().expect("non-Windows URL handler must resolve");
            assert!(handler.starts_with("/"));
            assert!(!handler.to_string_lossy().contains("xdg-open"));
        }
    }

    #[test]
    fn windows_explorer_path_is_derived_from_system_root() {
        assert_eq!(
            windows_explorer_from_system_root(Some(OsStr::new(r"D:\WinRoot"))),
            Some(PathBuf::from(r"D:\WinRoot\explorer.exe"))
        );
        assert_eq!(
            windows_explorer_from_system_root(Some(OsStr::new(r"D:\WinRoot\"))),
            Some(PathBuf::from(r"D:\WinRoot\explorer.exe"))
        );
        assert_eq!(
            windows_explorer_from_system_root(Some(OsStr::new(r"Z:\"))),
            Some(PathBuf::from(r"Z:\explorer.exe"))
        );
        for invalid in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("WinRoot")),
            Some(OsStr::new(r".\WinRoot")),
            Some(OsStr::new(r"..\WinRoot")),
            Some(OsStr::new(r"D:WinRoot")),
            Some(OsStr::new(r"\WinRoot")),
            Some(OsStr::new(r"/WinRoot")),
            Some(OsStr::new(r"\\server\share\WinRoot")),
            Some(OsStr::new(r"D:\WinRoot\..\evil")),
            Some(OsStr::new("D:\\WinRoot\0")),
        ] {
            assert_eq!(
                windows_explorer_from_system_root(invalid),
                None,
                "accepted invalid SystemRoot: {invalid:?}"
            );
        }
    }

    #[test]
    fn dispatch_uses_separate_native_arguments() {
        let expected = url_handler();
        let dispatch = url_dispatch();
        assert_eq!(
            dispatch.as_ref().map(|(program, _)| program),
            expected.as_ref()
        );
        if let Some((_, prefix)) = dispatch {
            if cfg!(target_os = "linux") {
                assert_eq!(prefix, Some("open"));
            } else {
                assert_eq!(prefix, None);
            }
        }
    }

    #[test]
    fn validated_url_is_the_only_opener_input() {
        let url = validate_url("https://example.test").unwrap();
        assert_eq!(url.as_str(), "https://example.test");
    }

    #[test]
    fn generic_opener_cannot_activate_file_urls() {
        assert!(validate_url("file:///tmp/report.txt").is_err());
    }

    #[test]
    fn file_opener_requires_local_authority_free_form() {
        assert!(is_local_file_url("file:///tmp/report.txt"));
        assert!(is_local_file_url("file:///tmp/report%2c1%5e2%5f3.txt"));
        assert!(validate_file_url("file:///tmp/report%2c1%5e2%5f3.txt").is_ok());
        assert!(validate_file_url("file:///tmp/src/lib(test).rs#L10-L20").is_ok());
        for uri in [
            "file://attacker/share",
            "file://server/share",
            "file://%2Ftmp/share",
            "file:///tmp/%2e%2e/etc/passwd",
            "file:///tmp/%2Fetc/passwd",
            "file:///tmp/%5cetc/passwd",
            "file:///tmp/..?foo",
            "file:///tmp/..#bar",
            "file:///..?foo",
            "file:///",
            "file:///?foo",
        ] {
            assert!(
                !is_local_file_url(uri),
                "accepted non-local file URI: {uri:?}"
            );
        }
    }

    #[test]
    fn scheme_structure_rejects_empty_relative_and_option_leading_targets() {
        for uri in [
            "http:",
            "https:",
            "mailto:",
            "http://",
            "https://",
            "http:///path",
            "https:///path",
            "http:relative/path",
            "https:relative/path",
            "http://-option/path",
            "https://-option/path",
            "mailto:-oProxyCommand=id",
        ] {
            assert!(
                validate_url(uri).is_err(),
                "accepted malformed URI structure: {uri:?}"
            );
        }
    }

    #[test]
    fn file_validation_rejects_remote_and_traversal_authorities() {
        for uri in [
            "file://attacker/share",
            "file://server/share",
            "file://%2Ftmp/share",
            "file:///tmp/../etc/passwd",
            "file:///tmp/%2e%2e/etc/passwd",
        ] {
            assert!(
                validate_file_url(uri).is_err(),
                "accepted unsafe file URI: {uri:?}"
            );
        }
    }

    #[test]
    fn generic_validation_cannot_issue_file_capability() {
        for uri in ["file:///tmp/report.txt", "file:///tmp/../etc/passwd"] {
            assert!(validate_url(uri).is_err());
        }
        assert!(validate_file_url("file:///tmp/report.txt").is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_linux_handler_is_reported_before_spawn() {
        assert!(!handler_available("/definitely/missing/bitty-gio"));
    }
}
