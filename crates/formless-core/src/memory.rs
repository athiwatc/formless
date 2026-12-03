//! User memory (SPEC §7.11): short, agent-written notes about stable user
//! preferences and facts, visible to the user and injected into new
//! Sessions' system prompts.

use anyhow::{bail, Result};
use formless_protocol::MemoryInfo;
use std::path::{Component, Path, PathBuf};

/// Longest note, in characters.
pub const MAX_CHARS: usize = 300;
/// Longest optimiser note (a migrated proposal, up to 800 characters).
pub const MAX_OPTIMISER_CHARS: usize = 800;
/// Longest scope label, in characters.
pub const MAX_SCOPE_CHARS: usize = 4096;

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
    validate_and_normalize_scope(text, scope).map(drop)
}

pub(crate) fn validate_and_normalize_scope(text: &str, scope: &str) -> Result<String> {
    validate_len(text, MAX_CHARS)?;
    normalize_scope(scope)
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

/// Validate and canonicalize a scope label before storing or comparing it.
pub fn normalize_scope(scope: &str) -> Result<String> {
    if scope.chars().count() > MAX_SCOPE_CHARS {
        bail!("memory scope exceeds {MAX_SCOPE_CHARS} characters");
    }
    if scope.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("memory scope cannot contain whitespace or control characters");
    }
    if scope == "global" {
        return Ok(scope.to_owned());
    }
    let Some(path) = scope.strip_prefix("project:") else {
        bail!("scope must be \"global\" or \"project:<absolute path>\"");
    };
    let Some((lexical, canonical)) = normalized_project_path(path) else {
        bail!("project scope must contain an absolute path in the platform's native form");
    };
    let canonical = canonical.filter(|path| {
        let scope = format!("project:{path}");
        scope.chars().count() <= MAX_SCOPE_CHARS
            && !scope.chars().any(|c| c.is_control() || c.is_whitespace())
    });
    let path = canonical.unwrap_or(lexical);
    Ok(format!("project:{path}"))
}

fn normalized_project_path(path: &str) -> Option<(String, Option<String>)> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }
    let mut lexical = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if lexical.file_name().is_some() {
                    lexical.pop();
                }
            }
            component => lexical.push(component.as_os_str()),
        }
    }
    let lexical = lexical.to_str()?.to_owned();
    let canonical = Path::new(&lexical)
        .canonicalize()
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned));
    Some((lexical, canonical))
}

/// Normalize persisted labels for reads without imposing new validation on
/// legacy data or writing the normalized value back to storage.
pub(crate) fn normalize_existing_scope(scope: &str) -> String {
    if scope == "global" {
        return scope.to_owned();
    }
    let Some(path) = scope.strip_prefix("project:") else {
        return scope.to_owned();
    };
    normalized_project_path(path)
        .map(|(lexical, canonical)| format!("project:{}", canonical.unwrap_or(lexical)))
        .unwrap_or_else(|| scope.to_owned())
}

pub(crate) fn scopes_equal(left: &str, right: &str) -> bool {
    normalize_existing_scope(left) == normalize_existing_scope(right)
}

pub(crate) fn prompt_contains_memory(prompt: &str, memory: &MemoryInfo) -> bool {
    let serialized_note = serde_json::json!({"id": memory.id, "text": memory.text}).to_string();
    prompt.contains(&serialized_note)
}

/// What kind of secret `text` seems to contain, if any: known key and
/// token formats, private keys, bearer tokens, JWTs, `password: …`-style
/// assignments and long random-looking strings.
pub fn find_secret(text: &str) -> Option<&'static str> {
    // The same scanner every stored or sent text goes through (#709).
    crate::secrets::scan(text)
}

/// The "User memory" block for the system prompt (empty without notes),
/// with scope metadata serialized separately from each note's content.
pub fn prompt_block(memories: &[MemoryInfo]) -> String {
    let enabled: Vec<&MemoryInfo> = memories.iter().filter(|m| m.enabled).collect();
    if enabled.is_empty() {
        return String::new();
    }
    let mut global = Vec::new();
    let mut projects = std::collections::BTreeMap::<String, Vec<serde_json::Value>>::new();
    for memory in enabled {
        let scope = normalize_existing_scope(&memory.scope);
        let note = serde_json::json!({"id": memory.id, "text": memory.text});
        if scope == "global" {
            global.push(note);
        } else if let Some(path) = scope.strip_prefix("project:") {
            projects.entry(path.to_owned()).or_default().push(note);
        }
    }
    let mut groups = Vec::new();
    if !global.is_empty() {
        groups.push(serde_json::json!({
            "scope": {"kind": "global"},
            "notes": global,
        }));
    }
    groups.extend(projects.into_iter().map(|(path, notes)| {
        serde_json::json!({
            "scope": {"kind": "project", "path": path},
            "notes": notes,
        })
    }));
    let serialized = serde_json::to_string(&groups).expect("memory prompt serialization");
    format!("\n\nUser memory (notes the user can see and edit; follow them, and remember/forget as the user asks):\n{serialized}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn memory(id: &str, scope: &str, text: &str, enabled: bool) -> MemoryInfo {
        MemoryInfo {
            id: id.into(),
            text: text.into(),
            scope: scope.into(),
            author: "user".into(),
            session_id: None,
            enabled,
            created_at: "t0".into(),
            updated_at: "t0".into(),
            last_used: None,
        }
    }

    #[test]
    fn scope_labels_are_canonicalized_and_bounded() {
        assert_eq!(normalize_scope("global").unwrap(), "global");
        assert_eq!(
            normalize_scope("project:/formless-scope-fixture//team/./app/").unwrap(),
            "project:/formless-scope-fixture/team/app"
        );
        assert!(normalize_scope("project:relative/team").is_err());
        assert!(normalize_scope("project:/formless scope fixture/app").is_err());
        assert!(normalize_scope(&format!("project:/{}", "x".repeat(MAX_SCOPE_CHARS))).is_err());
    }

    #[test]
    fn prompt_scope_metadata_is_serialized_separately_and_aliases_group() {
        let selected = memory(
            "m_project_a",
            "project:/formless-scope-fixture//team/./app/",
            "Prefers concise reviews",
            true,
        );
        let prompt = prompt_block(&[
            memory("m_global", "global", "Uses pnpm", true),
            selected.clone(),
            memory(
                "m_project_b",
                "project:/formless-scope-fixture/team/app",
                "Keeps examples minimal",
                true,
            ),
            memory(
                "m_disabled",
                "project:/formless-scope-fixture/team/app",
                "Disabled note",
                false,
            ),
        ]);
        let (_, payload) = prompt.split_once(":\n").unwrap();
        let groups: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(groups.as_array().unwrap().len(), 2);
        assert_eq!(groups[0]["scope"]["kind"], "global");
        assert_eq!(groups[0]["notes"][0]["text"], "Uses pnpm");
        assert_eq!(groups[1]["scope"]["kind"], "project");
        assert_eq!(
            groups[1]["scope"]["path"],
            "/formless-scope-fixture/team/app"
        );
        assert_eq!(groups[1]["notes"].as_array().unwrap().len(), 2);
        assert_eq!(groups[1]["notes"][0]["id"], "m_project_a");
        assert_eq!(groups[1]["notes"][0]["text"], "Prefers concise reviews");
        assert!(prompt_contains_memory(&prompt, &selected));
        assert!(!prompt_contains_memory(
            &prompt,
            &memory("m_missing", "global", "Uses yarn", true)
        ));
    }
}
