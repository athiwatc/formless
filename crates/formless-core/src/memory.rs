//! User memory (SPEC §7.11): short, agent-written notes about stable user
//! preferences and facts, visible to the user and injected into new
//! Sessions' system prompts.

use anyhow::{anyhow, bail, Result};
use formless_protocol::MemoryInfo;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// Longest note, in characters.
pub const MAX_CHARS: usize = 300;
/// Longest optimiser note (a migrated proposal, up to 800 characters).
pub const MAX_OPTIMISER_CHARS: usize = 800;

/// Trimmed text with whitespace collapsed (what is stored).
pub fn clean(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Lowercased [`clean`] text: two notes with the same key are duplicates.
pub fn dedup_key(text: &str) -> String {
    clean(text).to_lowercase()
}

/// Does a note hold a personal detail the user may not want kept
/// (`memory.confirm_writes = "sensitive"`): health, money, contacts,
/// where they live, family, beliefs? A word-list heuristic.
pub fn looks_sensitive(text: &str) -> bool {
    let t = text.to_lowercase();
    const WORDS: &[&str] = &[
        "health",
        "medical",
        "diagnos",
        "medication",
        "doctor",
        "therapy",
        "pregnan",
        "salary",
        "income",
        "debt",
        "bank",
        "account number",
        "credit card",
        "tax",
        "address",
        "lives in",
        "live in",
        "home is",
        "phone",
        "email",
        "birthday",
        "date of birth",
        "wife",
        "husband",
        "partner",
        "child",
        "kids",
        "daughter",
        "son ",
        "religio",
        "church",
        "politic",
        "vote",
        "sexual",
        "ethnic",
        "passport",
        "ssn",
    ];
    WORDS.iter().any(|w| t.contains(w))
        || t.contains('@')
        || t.chars().filter(char::is_ascii_digit).count() >= 7
}

/// Validate a note and its scope: `global` or `project:<absolute path>`.
pub fn validate(text: &str, scope: &str) -> Result<()> {
    validate_len(text, MAX_CHARS)?;
    normalize_scope(scope).map(|_| ())
}

pub(crate) fn validate_len(text: &str, max: usize) -> Result<()> {
    let text = clean(text);
    if text.is_empty() {
        bail!("memory text is empty");
    }
    if let Some(what) = find_secret(&text) {
        bail!("refused: memory looks like it contains a secret ({what}); memory is sent to the model every Session, so never store credentials");
    }
    if text.chars().count() > max {
        bail!("memory text is longer than {max} characters; keep notes short");
    }
    Ok(())
}

/// A scope is stored in a prompt heading and used as part of a deduplication key.
const MAX_SCOPE_BYTES: usize = 4096;

fn check_scope_text(scope: &str) -> Result<()> {
    if scope.len() > MAX_SCOPE_BYTES {
        bail!("memory scope exceeds {MAX_SCOPE_BYTES} UTF-8 bytes");
    }
    if scope.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) {
        bail!("memory scope contains whitespace or control characters");
    }
    Ok(())
}

pub(crate) fn normalize_scope(scope: &str) -> Result<String> {
    if scope == "global" {
        return Ok(scope.to_owned());
    }
    check_scope_text(scope)?;
    let path = scope
        .strip_prefix("project:")
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| anyhow!("scope must be \"global\" or \"project:<absolute path>\""))?;
    // A scope is a label. In particular, do not open Windows network shares
    // or device namespaces on behalf of a memory writer or while rendering.
    #[cfg(windows)]
    let local = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_) => true,
            std::path::Prefix::UNC(server, share)
            | std::path::Prefix::VerbatimUNC(server, share)
                if !server.is_empty() && !share.is_empty() =>
            {
                false
            }
            _ => bail!("device paths are not project memory scopes"),
        },
        _ => bail!("project memory scope requires an absolute drive or share path"),
    };
    #[cfg(not(windows))]
    let local = true;
    let resolved = local.then(|| std::fs::canonicalize(path).ok()).flatten();
    let mut normalized = PathBuf::new();
    for part in resolved.as_deref().unwrap_or(path).components() {
        match part {
            Component::CurDir => (),
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(part),
        }
    }
    let value = format!(
        "project:{}",
        normalized
            .to_str()
            .ok_or_else(|| anyhow!("project memory path is not UTF-8"))?
    );
    check_scope_text(&value)?;
    Ok(value)
}

/// What kind of secret `text` seems to contain, if any: known key and
/// token formats, private keys, bearer tokens, JWTs, `password: …`-style
/// assignments and long random-looking strings.
pub fn find_secret(text: &str) -> Option<&'static str> {
    // The same scanner every stored or sent text goes through (#709).
    crate::secrets::scan(text)
}

/// The "User memory" block for the system prompt (empty without notes):
/// global notes first, then project notes grouped by path.
pub fn prompt_block(memories: &[MemoryInfo]) -> String {
    let mut global = Vec::new();
    let mut projects = BTreeMap::<String, Vec<&MemoryInfo>>::new();
    for note in memories.iter().filter(|note| note.enabled) {
        if note.scope == "global" {
            global.push(note);
        } else if let Ok(scope) = normalize_scope(&note.scope) {
            projects.entry(scope).or_default().push(note);
        }
    }
    if global.is_empty() && projects.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\nUser memory (notes the user can see and edit; follow them, and remember/forget as the user asks):",
    );
    for note in global {
        out.push_str(&format!("\n- {} [{}]", note.text, note.id));
    }
    for (scope, notes) in projects {
        out.push_str(&format!(
            "\nWhen working in {}:",
            &scope["project:".len()..]
        ));
        let mut seen = BTreeSet::new();
        for note in notes {
            if seen.insert(dedup_key(&note.text)) {
                out.push_str(&format!("\n- {} [{}]", note.text, note.id));
            }
        }
    }
    out
}
