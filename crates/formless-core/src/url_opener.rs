//! The Windows opener passes borrowed UTF-16 strings to ShellExecuteW.

use std::io;

fn invalid_target() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "only absolute HTTP(S) URLs and file targets can be opened",
    )
}

fn validate_http_url(target: &str) -> io::Result<()> {
    if target.is_empty() || target.chars().any(char::is_control) {
        return Err(invalid_target());
    }
    let Some((scheme, _)) = target.split_once("://") else {
        return Err(invalid_target());
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid_target());
    }
    let parsed = reqwest::Url::parse(target).map_err(|_| invalid_target())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return Err(invalid_target());
    }
    Ok(())
}

fn has_url_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

fn validate_external_target(target: &str) -> io::Result<bool> {
    if target.is_empty() || target.chars().any(char::is_control) {
        return Err(invalid_target());
    }
    let Some((scheme, rest)) = target.split_once(':') else {
        return Ok(false);
    };
    if cfg!(windows) && scheme.len() == 1 && (rest.starts_with('\\') || rest.starts_with('/')) {
        return Ok(false);
    }
    if !has_url_scheme(scheme) {
        return Ok(false);
    }
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        validate_http_url(target)?;
        return Ok(true);
    }
    if scheme.eq_ignore_ascii_case("file")
        && rest.starts_with("//")
        && reqwest::Url::parse(target).is_ok_and(|parsed| parsed.scheme() == "file")
    {
        return Ok(false);
    }
    Err(invalid_target())
}

/// Open an absolute HTTP(S) URL with the system's default browser.
pub fn open_url(target: &str) -> io::Result<()> {
    open_url_with(target, open_target)
}

pub(crate) fn open_url_with(
    target: &str,
    opener: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<()> {
    validate_http_url(target)?;
    opener(target)
}

/// Open an HTTP(S) URL, a file URL, or a file path with the system opener.
pub fn open_external(target: &str) -> io::Result<()> {
    if validate_external_target(target)? {
        open_url(target)
    } else {
        open_target(target)
    }
}

#[cfg(target_os = "windows")]
fn open_target_with(
    target: &str,
    execute: impl FnOnce(&[u16], &[u16], Option<&[u16]>, Option<&[u16]>, i32) -> isize,
) -> io::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let wide_target: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let result = execute(&verb, &wide_target, None, None, SW_SHOWNORMAL);
    if result <= 32 {
        Err(io::Error::other("Windows could not open the target"))
    } else {
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn open_target(target: &str) -> io::Result<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;

    open_target_with(
        target,
        // SAFETY: open_target_with keeps both NUL-terminated UTF-16 buffers alive
        // until this call returns and supplies no parameters or working directory.
        |verb, target, parameters, directory, show_command| unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                target.as_ptr(),
                parameters.map_or(std::ptr::null(), |value| value.as_ptr()),
                directory.map_or(std::ptr::null(), |value| value.as_ptr()),
                show_command,
            ) as isize
        },
    )
}

#[cfg(target_os = "macos")]
fn open_target(target: &str) -> io::Result<()> {
    std::process::Command::new("open")
        .arg(target)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_target(target: &str) -> io::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(target)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(not(any(unix, target_os = "windows")))]
fn open_target(_target: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no system opener is available",
    ))
}

#[cfg(test)]
mod tests {
    const AUTHORIZATION_URLS: [&str; 2] = [
        "https://provider.example/oauth/authorize?response_type=code&client_id=client%20id&redirect_uri=http://127.0.0.1:8977/callback&scope=openid profile&state=space and \"quotes\" | ^&display=naïve",
        "https://mcp.example/oauth/authorize?client_id=fixture&resource=https%3A%2F%2Fmcp.example%2Fapi&redirect_uri=http://127.0.0.1:8978/callback&state=space and \"quotes\" | ^&display=café",
    ];

    #[test]
    fn opener_passes_provider_and_mcp_authorization_urls_unchanged_once() {
        for url in AUTHORIZATION_URLS {
            let mut calls = 0;
            let mut opened = None;
            super::open_url_with(url, |target| {
                calls += 1;
                opened = Some(target.to_owned());
                Ok(())
            })
            .unwrap();
            assert_eq!(calls, 1);
            assert_eq!(opened.as_deref(), Some(url));
        }
    }

    #[test]
    fn opener_rejects_non_http_schemes_before_dispatch() {
        for url in [
            "file:///tmp/fixture",
            "ftp://provider.example/login",
            "mailto:login@example.test",
            "https:provider.example/login",
            "https://provider.example/\nlogin",
        ] {
            let mut called = false;
            let error = super::open_url_with(url, |_| {
                called = true;
                Ok(())
            })
            .unwrap_err();
            assert!(!called, "{url:?}");
            assert!(!error.to_string().contains(url));
        }
    }

    #[test]
    fn opener_errors_do_not_include_authorization_url_values() {
        let url = "https://provider.example/oauth/authorize?state=sensitive-state";
        let error =
            super::open_url_with(url, |_| Err(std::io::Error::other("launch failed"))).unwrap_err();
        assert_eq!(error.to_string(), "launch failed");
        assert!(!error.to_string().contains(url));
    }

    #[test]
    fn opener_rejects_unapproved_external_schemes() {
        let error = super::open_external("ftp://example.test/file").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!error.to_string().contains("ftp://example.test/file"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_native_call_receives_open_verb_and_unchanged_utf16_targets() {
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let expected_verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        for target in AUTHORIZATION_URLS {
            let expected_target: Vec<u16> =
                target.encode_utf16().chain(std::iter::once(0)).collect();
            let result = super::open_target_with(
                target,
                |verb, wide_target, parameters, directory, show_command| {
                    assert_eq!(verb, expected_verb.as_slice());
                    assert_eq!(wide_target, expected_target.as_slice());
                    assert!(parameters.is_none());
                    assert!(directory.is_none());
                    assert_eq!(show_command, SW_SHOWNORMAL);
                    33
                },
            );
            assert!(result.is_ok());
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_native_call_maps_shell_execute_failure_codes() {
        for result in [0, 32] {
            let error =
                super::open_target_with("https://provider.example/authorize", |_, _, _, _, _| {
                    result
                })
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::Other);
            assert_eq!(error.to_string(), "Windows could not open the target");
        }
        assert!(
            super::open_target_with("https://provider.example/authorize", |_, _, _, _, _| 33)
                .is_ok()
        );
    }
}
