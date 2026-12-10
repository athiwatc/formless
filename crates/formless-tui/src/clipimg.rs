//! Reading an image from the system clipboard (SPEC §5.6) with the
//! platform's own tools, so no image library is linked in:
//! macOS `osascript`, Wayland `wl-paste`, X11 `xclip`, Windows PowerShell.

use std::process::{Command, Stdio};
use std::time::Duration;

pub(super) const SIZE_LIMIT_ERROR: &str = "clipboard image exceeds the attachment size limit";

/// PNG bytes of the clipboard's image, or why there is none.
pub fn read_png(max_bytes: usize) -> Result<Vec<u8>, String> {
    if cfg!(target_os = "macos") {
        let out = run(
            "osascript",
            &["-e", "get the clipboard as «class PNGf»"],
            max_bytes.saturating_mul(2).saturating_add(64),
        )?;
        let bytes = parse_applescript_data(&String::from_utf8_lossy(&out))
            .ok_or_else(|| "no image on the clipboard".to_string())?;
        return within_limit(bytes, max_bytes);
    }
    if cfg!(windows) {
        let script = "Add-Type -AssemblyName System.Windows.Forms; \
            $i = [System.Windows.Forms.Clipboard]::GetImage(); \
            if ($i) { $m = New-Object IO.MemoryStream; \
            $i.Save($m, [System.Drawing.Imaging.ImageFormat]::Png); \
            [Convert]::ToBase64String($m.ToArray()) }";
        let output_limit = max_bytes
            .saturating_add(2)
            .checked_div(3)
            .unwrap_or(usize::MAX)
            .saturating_mul(4)
            .saturating_add(64);
        let out = run(
            "powershell",
            &["-NoProfile", "-Command", script],
            output_limit,
        )?;
        use base64::Engine;
        let text = String::from_utf8_lossy(&out);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(text.trim())
            .map_err(|_| "no image on the clipboard".to_string())?;
        return within_limit(bytes, max_bytes);
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let out = if wayland {
        run(
            "wl-paste",
            &["--no-newline", "--type", "image/png"],
            max_bytes,
        )
    } else {
        run(
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"],
            max_bytes,
        )
    };
    out.map_err(|e| {
        format!(
            "{e} (install {} for image paste)",
            if wayland { "wl-clipboard" } else { "xclip" }
        )
    })
    .and_then(non_empty)
}

fn within_limit(bytes: Vec<u8>, max_bytes: usize) -> Result<Vec<u8>, String> {
    if bytes.len() > max_bytes {
        Err(SIZE_LIMIT_ERROR.into())
    } else {
        non_empty(bytes)
    }
}

fn non_empty(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    if bytes.starts_with(b"\x89PNG") {
        Ok(bytes)
    } else {
        Err("no image on the clipboard".into())
    }
}

fn run(cmd: &str, args: &[&str], max_output_bytes: usize) -> Result<Vec<u8>, String> {
    let mut command = Command::new(cmd);
    command.args(args);
    run_bounded(command, Duration::from_secs(2), max_output_bytes)
}

fn run_bounded(
    command: Command,
    deadline: Duration,
    max_output_bytes: usize,
) -> Result<Vec<u8>, String> {
    // Use a worker so callers can already be inside a Tokio runtime. Drain
    // stdout while waiting, including when the image is larger than a pipe.
    std::thread::Builder::new()
        .name("formless-clipboard".into())
        .spawn(move || {
            use tokio::io::AsyncReadExt;
            let name = command.get_program().to_string_lossy().into_owned();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("clipboard helper runtime: {error}"))?;
            runtime.block_on(async move {
                let mut child = tokio::process::Command::from(command)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|error| format!("can't run {name}: {error}"))?;
                let mut stdout = child.stdout.take().expect("piped clipboard output");
                let mut bytes = Vec::new();
                let result = tokio::time::timeout(deadline, async {
                    let mut stdout = stdout.take(max_output_bytes.saturating_add(1) as u64);
                    stdout
                        .read_to_end(&mut bytes)
                        .await
                        .map_err(|error| format!("clipboard helper {name}: {error}"))?;
                    if bytes.len() > max_output_bytes {
                        let _ = child.kill().await;
                        return Err(SIZE_LIMIT_ERROR.to_string());
                    }
                    let status = child
                        .wait()
                        .await
                        .map_err(|error| format!("clipboard helper {name}: {error}"))?;
                    if status.success() {
                        Ok(bytes)
                    } else {
                        Err("no image on the clipboard".into())
                    }
                })
                .await;
                match result {
                    Ok(result) => result,
                    Err(_) => {
                        let _ = child.kill().await;
                        Err(format!("clipboard helper timed out ({name})"))
                    }
                }
            })
        })
        .map_err(|error| format!("can't start clipboard worker: {error}"))?
        .join()
        .map_err(|_| "clipboard worker panicked".to_string())?
}

/// AppleScript prints clipboard data as `«data PNGf89504E47…»`.
fn parse_applescript_data(text: &str) -> Option<Vec<u8>> {
    let start = text.find("«data PNGf")? + "«data PNGf".len();
    let hex = text[start..].split('»').next()?;
    let bytes: Option<Vec<u8>> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect();
    bytes.and_then(|b| non_empty(b).ok())
}

/// A single existing absolute file, pasted literally, as a local file URL,
/// or with terminal shell quoting. Parsing never expands or executes text.
/// Prefer an exact literal filename before interpreting backslashes/quotes.
pub fn dropped_file(pasted: &str) -> Option<std::path::PathBuf> {
    dropped_file_with(pasted, cfg!(windows), |text| {
        let path = if text.starts_with("file://") {
            url::Url::parse(text).ok()?.to_file_path().ok()?
        } else {
            std::path::PathBuf::from(text)
        };
        (path.is_absolute() && path.is_file()).then_some(path)
    })
}

fn dropped_file_with(
    pasted: &str,
    windows: bool,
    existing: impl Fn(&str) -> Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    let source = pasted.trim_matches(['\r', '\n']);
    if source.trim().is_empty() || source.contains(['\r', '\n', '\0']) {
        return None;
    }
    if let Some(path) = existing(source).or_else(|| existing(source.trim())) {
        return Some(path);
    }
    // Native Windows paths are not POSIX words: their ordinary backslashes
    // are separators. After exact-file checks, support the legacy escaped
    // space form without consuming any other backslash.
    if windows {
        let native = source.trim();
        let native = native
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(native);
        if let Some(path) = existing(native) {
            return Some(path);
        }
        if native.contains("\\ ") {
            let mut decoded = String::with_capacity(native.len());
            let mut chars = native.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\\' && chars.peek() == Some(&' ') {
                    chars.next();
                    decoded.push(' ');
                } else {
                    decoded.push(c);
                }
            }
            if let Some(path) = existing(&decoded) {
                return Some(path);
            }
        }
    }
    // shlex discards shell comments. A paste is data, so declining the path
    // is safer than attaching one word and silently losing the remaining text.
    if has_shell_comment(source) {
        return None;
    }
    let words = shlex::split(source)?;
    match words.as_slice() {
        [word] => existing(word),
        _ => None,
    }
}

/// Match shlex's comment boundary without interpreting the path: only an
/// unquoted, unescaped # at the start of a word starts a shell comment.
fn has_shell_comment(source: &str) -> bool {
    let mut quote = None;
    let mut word = false;
    let mut chars = source.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                }
            }
            Some('"') => match c {
                '\\' => {
                    chars.next();
                }
                '"' => quote = None,
                _ => {}
            },
            None => match c {
                '\\' => {
                    chars.next();
                    word = true;
                }
                '\'' | '"' => {
                    quote = Some(c);
                    word = true;
                }
                ' ' | '\t' | '\n' => word = false,
                '#' if !word => return true,
                _ => word = true,
            },
            _ => unreachable!("only shell quote characters are stored"),
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_helper_child_fixture() {
        use std::io::Write;
        match std::env::var("FORMLESS_CLIPBOARD_CHILD_FIXTURE").as_deref() {
            Ok("hang") => loop {
                std::thread::park();
            },
            Ok("bytes") => std::io::stdout()
                .lock()
                .write_all(&[0x89; 128 * 1024])
                .unwrap(),
            _ => {}
        }
    }

    #[test]
    fn clipboard_helpers_have_a_deadline_and_can_write_more_than_a_pipe() {
        let command = |mode| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "clipimg::tests::clipboard_helper_child_fixture",
                    "--nocapture",
                ])
                .env("FORMLESS_CLIPBOARD_CHILD_FIXTURE", mode);
            command
        };
        let bytes = run_bounded(command("bytes"), Duration::from_secs(5), 256 * 1024).unwrap();
        assert_eq!(
            bytes.iter().filter(|&&byte| byte == 0x89).count(),
            128 * 1024
        );
        let error = run_bounded(command("bytes"), Duration::from_secs(5), 1024).unwrap_err();
        assert_eq!(error, SIZE_LIMIT_ERROR);
        let start = std::time::Instant::now();
        let error =
            run_bounded(command("hang"), Duration::from_millis(100), 128 * 1024).unwrap_err();
        assert!(error.contains("clipboard helper timed out"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn parses_applescript_png_data() {
        assert_eq!(
            parse_applescript_data("«data PNGf89504E470D0A»\n").unwrap(),
            vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A]
        );
        assert!(parse_applescript_data("«data TIFF0000»").is_none());
        assert!(parse_applescript_data("hello").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn dropped_paths_decode_shell_quoting_without_rewriting_literal_files() {
        let dir = std::env::temp_dir().join(format!("fl-drop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        for name in [
            "shot (1).png",
            "shot & '$;*#?[]`\"|<> ไทย.png",
            "slash\\ space.png",
            "tail.png ",
        ] {
            let file = dir.join(name);
            std::fs::write(&file, b"x").unwrap();
            let plain = file.to_str().unwrap();
            // Terminal/iTerm-style escaping, including backslash parity.
            let escaped: String = plain
                .chars()
                .flat_map(|c| {
                    let escape = " \\()&'\"$;*#?[]`|<>".contains(c);
                    if escape {
                        vec!['\\', c]
                    } else {
                        vec![c]
                    }
                })
                .collect();
            let single = format!("'{}'", plain.replace('\'', "'\\''"));
            let double = format!(
                "\"{}\"",
                plain
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('$', "\\$")
                    .replace('`', "\\`")
            );
            for input in [plain.to_owned(), escaped, single, double] {
                assert_eq!(dropped_file(&input), Some(file.clone()), "{input:?}");
            }
        }
        let file = dir.join("literal\\ space.png");
        std::fs::write(&file, b"literal").unwrap();
        std::fs::write(dir.join("literal space.png"), b"different").unwrap();
        assert_eq!(dropped_file(file.to_str().unwrap()), Some(file));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dropped_paths_reject_incomplete_or_multiple_shell_words() {
        let dir = std::env::temp_dir().join(format!("fl-drop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let first = dir.join("first.png");
        let second = dir.join("second.png");
        std::fs::write(&first, b"x").unwrap();
        std::fs::write(&second, b"x").unwrap();
        let quoted = format!("'{}'", first.display());
        for input in [
            format!("{quoted} '{}'", second.display()),
            format!("'{}", first.display()),
            format!("{}\\", first.display()),
            format!("{quoted}\n{}", second.display()),
            format!("{quoted}; echo hello"),
            "relative.png".into(),
            "$HOME/first.png".into(),
            "~/first.png".into(),
            dir.display().to_string(),
        ] {
            assert!(dropped_file(&input).is_none(), "{input:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn windows_drop_dispatch_keeps_drive_and_unc_separators() {
        // Exercise the Windows dispatch on Linux too; filesystem validity is
        // supplied explicitly, not inferred from Linux's Path rules.
        for (input, expected) in [
            (r"C:\Temp\shot\ (1).png", r"C:\Temp\shot (1).png"),
            (
                r"\\server\share\shot\ (1).png",
                r"\\server\share\shot (1).png",
            ),
            (r#""C:\Temp\shot\ (1).png""#, r"C:\Temp\shot (1).png"),
        ] {
            let result = dropped_file_with(input, true, |candidate| {
                (candidate == expected).then(|| expected.into())
            });
            assert_eq!(result, Some(expected.into()), "{input}");
        }
        let literal = r"C:\Temp\literal\ space.png";
        let sibling = r"C:\Temp\literal space.png";
        assert_eq!(
            dropped_file_with(literal, true, |candidate| {
                [literal, sibling]
                    .contains(&candidate)
                    .then(|| candidate.into())
            }),
            Some(literal.into())
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_native_drops_keep_separators_and_exact_file_precedence() {
        let dir = std::env::temp_dir().join(format!("fl drop {}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("shot (1).png");
        std::fs::write(&file, b"x").unwrap();
        let plain = file.to_str().unwrap();
        let escaped = plain.replace(' ', "\\ ");
        for input in [plain.to_owned(), escaped.clone(), format!("\"{escaped}\"")] {
            assert_eq!(dropped_file(&input), Some(file.clone()));
        }
        std::fs::create_dir(dir.join("literal")).unwrap();
        let exact = dir.join("literal").join(" space.png");
        std::fs::write(&exact, b"exact").unwrap();
        std::fs::write(dir.join("literal space.png"), b"other").unwrap();
        assert_eq!(dropped_file(exact.to_str().unwrap()), Some(exact));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dropped_paths_do_not_discard_shell_comment_tails() {
        let dir = std::env::temp_dir().join(format!("fl-drop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("notes.txt");
        std::fs::write(&file, b"fixture").unwrap();
        for input in [
            format!("'{}' # keep these instructions", file.display()),
            format!("{} # instructions", file.display()),
            format!("\"{}\" \t# instructions", file.display()),
        ] {
            assert!(dropped_file(&input).is_none(), "{input}");
        }
        let hash = dir.join("has space#tail.txt");
        std::fs::write(&hash, b"hash").unwrap();
        let plain = hash.to_str().unwrap();
        for input in [
            plain.to_owned(),
            format!("'{plain}'"),
            format!("\"{plain}\""),
            plain.replace(' ', "\\ "),
            plain.replace(' ', "\\ ").replace('#', "\\#"),
        ] {
            assert_eq!(dropped_file(&input), Some(hash.clone()), "{input}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recognises_dropped_paths() {
        let dir = std::env::temp_dir().join(format!("fl drop {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("shot #1 %.png");
        std::fs::write(&file, b"x").unwrap();
        let plain = file.to_string_lossy().to_string();
        assert_eq!(dropped_file(&format!("'{plain}'")).as_ref(), Some(&file));
        assert_eq!(dropped_file(&format!("\"{plain}\"")).as_ref(), Some(&file));
        assert_eq!(
            dropped_file(&plain.replace(' ', "\\ ")).as_ref(),
            Some(&file)
        );
        assert_eq!(
            dropped_file(url::Url::from_file_path(&file).unwrap().as_str()).as_ref(),
            Some(&file)
        );
        assert!(dropped_file("just some text").is_none());
        assert!(dropped_file("relative.png").is_none());
        assert!(dropped_file(&format!("{plain}\nmore")).is_none());
    }
}
