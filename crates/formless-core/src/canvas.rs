use crate::{storage::CanvasArtifactRecord, Paths, Store};
use anyhow::{anyhow, bail, Context, Result};
use formless_protocol::CanvasVersionInfo;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;

const MARKER: &str = "canvas:v1:";
pub(crate) const MAX_CANVAS_BYTES: usize = 1_000_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Metadata {
    canvas_id: String,
    name: String,
    kind: String,
    #[serde(default)]
    language: Option<String>,
    version: u64,
    author: String,
    #[serde(default)]
    parent_version_id: Option<String>,
    #[serde(default)]
    restored_from_version_id: Option<String>,
}

#[derive(Debug, Clone)]
struct Record {
    artifact: CanvasArtifactRecord,
    metadata: Metadata,
}

#[derive(Debug, Clone)]
pub(crate) enum SaveOutcome {
    Saved(CanvasVersionInfo),
    Conflict(Option<CanvasVersionInfo>),
}

struct UserSave {
    steer_run_id: Option<String>,
    queue_followup: bool,
}

fn metadata(record: &CanvasArtifactRecord) -> Option<Metadata> {
    let metadata = serde_json::from_str::<Metadata>(record.preview.strip_prefix(MARKER)?).ok()?;
    let path_extension = std::path::Path::new(&record.path)
        .extension()
        .and_then(|extension| extension.to_str())?;
    let version_has_parent = if metadata.version == 1 {
        metadata.parent_version_id.is_none()
    } else {
        metadata
            .parent_version_id
            .as_deref()
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
    };
    (uuid::Uuid::parse_str(&record.id).is_ok()
        && uuid::Uuid::parse_str(&metadata.canvas_id).is_ok()
        && metadata.version > 0
        && version_has_parent
        && metadata
            .restored_from_version_id
            .as_deref()
            .is_none_or(|id| uuid::Uuid::parse_str(id).is_ok())
        && matches!(metadata.author.as_str(), "agent" | "user")
        && validate_name(&metadata.name).is_ok()
        && validate_kind(&metadata.kind).is_ok()
        && validate_language(metadata.language.as_deref()).is_ok()
        && path_extension == extension(&metadata.kind))
    .then_some(metadata)
}

fn records(store: &Store, session_id: &str) -> Result<Vec<Record>> {
    Ok(store
        .canvas_artifacts(session_id)?
        .into_iter()
        .filter_map(|artifact| {
            Some(Record {
                metadata: metadata(&artifact)?,
                artifact,
            })
        })
        .collect())
}

fn version_info(record: &Record) -> CanvasVersionInfo {
    CanvasVersionInfo {
        version_id: record.artifact.id.clone(),
        canvas_id: record.metadata.canvas_id.clone(),
        name: record.metadata.name.clone(),
        kind: record.metadata.kind.clone(),
        language: record.metadata.language.clone(),
        version: record.metadata.version,
        author: record.metadata.author.clone(),
        parent_version_id: record.metadata.parent_version_id.clone(),
        restored_from_version_id: record.metadata.restored_from_version_id.clone(),
        created_at: record.artifact.created_at.clone(),
    }
}

fn canvas_records(store: &Store, session_id: &str, canvas_id: &str) -> Result<Vec<Record>> {
    let mut versions = records(store, session_id)?
        .into_iter()
        .filter(|record| record.metadata.canvas_id == canvas_id)
        .collect::<Vec<_>>();
    versions.sort_by(|left, right| {
        left.metadata
            .version
            .cmp(&right.metadata.version)
            .then_with(|| left.artifact.created_at.cmp(&right.artifact.created_at))
    });
    Ok(versions)
}

fn head(versions: &[Record]) -> Option<&Record> {
    versions.last()
}

fn validate_name(name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        bail!("Canvas name must be 1–100 printable characters");
    }
    Ok(())
}

pub(crate) fn validate_kind(kind: &str) -> Result<()> {
    if !matches!(kind, "markdown" | "code" | "html" | "mermaid" | "csv") {
        bail!("Canvas kind must be markdown, code, html, mermaid, or csv");
    }
    Ok(())
}

fn validate_language(language: Option<&str>) -> Result<()> {
    if language.is_some_and(|language| {
        language.len() > 40
            || !language
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '_' | '#'))
    }) {
        bail!("Canvas language must be a short syntax-highlighting label");
    }
    Ok(())
}

fn validate_content(content: &str) -> Result<()> {
    if content.len() > MAX_CANVAS_BYTES {
        bail!("Canvas content exceeds the 1 MB limit");
    }
    Ok(())
}

fn extension(kind: &str) -> &'static str {
    match kind {
        "markdown" => "md",
        "html" => "html",
        "mermaid" => "mmd",
        "csv" => "csv",
        _ => "txt",
    }
}

fn artifact_path(paths: &Paths, kind: &str) -> PathBuf {
    paths.data_dir.join("artifacts").join(format!(
        "canvas-{}.{}",
        uuid::Uuid::new_v4(),
        extension(kind)
    ))
}

fn read_content(paths: &Paths, record: &Record) -> Result<String> {
    let bytes = crate::attachment_access::read_artifact_record(
        paths,
        &record.artifact.path,
        record.artifact.bytes,
    )?;
    String::from_utf8(bytes).context("Canvas version is not UTF-8")
}

fn record_value(record: &Record) -> Value {
    serde_json::to_value(version_info(record)).unwrap_or(Value::Null)
}

fn save_version(
    paths: &Paths,
    store: &Store,
    session_id: &str,
    canvas_id: Option<&str>,
    new_canvas: Option<(&str, &str, Option<&str>)>,
    content: &str,
    author: &str,
    expected_head: Option<&str>,
    restored_from: Option<&str>,
    user_save: Option<UserSave>,
) -> Result<(SaveOutcome, Option<formless_protocol::MessageInfo>)> {
    validate_content(content)?;
    if let Some((name, kind, language)) = new_canvas {
        validate_name(name)?;
        validate_kind(kind)?;
        validate_language(language)?;
    }
    anyhow::ensure!(matches!(author, "agent" | "user"), "invalid Canvas author");

    let mut created_path = None;
    let result = store.transaction(|transaction| {
        let versions = match canvas_id {
            Some(canvas_id) => canvas_records(transaction, session_id, canvas_id)?,
            None => Vec::new(),
        };
        if canvas_id.is_some() && versions.is_empty() {
            bail!("Canvas not found in this Session");
        }
        let current = head(&versions);
        let current_info = current.map(version_info);
        if expected_head.is_some_and(|expected| {
            current_info
                .as_ref()
                .is_none_or(|head| head.version_id != expected)
        }) {
            return Ok((SaveOutcome::Conflict(current_info), None));
        }
        if let Some((name, kind, language)) = new_canvas {
            if records(transaction, session_id)?.iter().any(|record| {
                record.metadata.name.eq_ignore_ascii_case(name.trim())
                    && Some(record.metadata.canvas_id.as_str()) != canvas_id
            }) {
                bail!("A Canvas with that name already exists in this Session");
            }
            validate_language(language)?;
            if current.is_some() {
                bail!("new Canvas unexpectedly has a head version");
            }
            validate_kind(kind)?;
        }
        let restored = if let Some(restored_from) = restored_from {
            let source = versions
                .iter()
                .find(|record| record.artifact.id == restored_from)
                .context("restore source is not a version of this Canvas")?;
            Some(read_content(paths, source)?)
        } else {
            None
        };
        let content = restored.as_deref().unwrap_or(content);
        validate_content(content)?;
        let (canvas_id, name, kind, language, parent_version_id) = match current {
            Some(current) => (
                current.metadata.canvas_id.clone(),
                current.metadata.name.clone(),
                current.metadata.kind.clone(),
                current.metadata.language.clone(),
                Some(current.artifact.id.clone()),
            ),
            None => {
                let (name, kind, language) = new_canvas.context("Canvas details required")?;
                (
                    uuid::Uuid::new_v4().to_string(),
                    name.trim().to_string(),
                    kind.to_string(),
                    language.map(str::to_string),
                    None,
                )
            }
        };
        let version = versions
            .last()
            .map_or(1, |record| record.metadata.version.saturating_add(1));
        let metadata = Metadata {
            canvas_id,
            name,
            kind: kind.clone(),
            language,
            version,
            author: author.to_string(),
            parent_version_id,
            restored_from_version_id: restored_from.map(str::to_string),
        };
        let path = artifact_path(paths, &kind);
        std::fs::create_dir_all(path.parent().context("artifact directory missing")?)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        created_path = Some(path.clone());
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        let preview = format!("{MARKER}{}", serde_json::to_string(&metadata)?);
        let id = transaction.save_artifact(
            Some(session_id),
            &path.to_string_lossy(),
            &preview,
            content.len() as i64,
        )?;
        let artifact = transaction
            .canvas_artifacts(session_id)?
            .into_iter()
            .find(|artifact| artifact.id == id)
            .context("saved Canvas version could not be read back")?;
        let version = version_info(&Record { artifact, metadata });
        let message = if let Some(user_save) = user_save {
            let (content, metadata) = user_message(&version, user_save.steer_run_id.as_deref());
            let message =
                transaction.append_message_meta(session_id, "user", &content, Some(metadata))?;
            if user_save.queue_followup {
                transaction.enqueue_message(
                    session_id,
                    &format!(
                        "Continue by reading Canvas version {} with read_artifact before acting.",
                        version.version_id
                    ),
                )?;
            }
            Some(message)
        } else {
            None
        };
        Ok((SaveOutcome::Saved(version), message))
    });
    if result.is_err() {
        if let Some(path) = created_path {
            let _ = std::fs::remove_file(path);
        }
    }
    result
}

pub(crate) fn open(
    paths: &Paths,
    store: &Store,
    session_id: &str,
    name: &str,
    kind: &str,
    language: Option<&str>,
) -> Result<Value> {
    validate_name(name)?;
    validate_kind(kind)?;
    validate_language(language)?;
    let mut named = records(store, session_id)?
        .into_iter()
        .filter(|record| record.metadata.name.eq_ignore_ascii_case(name.trim()))
        .collect::<Vec<_>>();
    named.sort_by(|left, right| left.metadata.version.cmp(&right.metadata.version));
    if let Some(record) = named.pop() {
        if record.metadata.kind != kind {
            bail!("Canvas already exists with kind '{}'", record.metadata.kind);
        }
        return Ok(json!({"canvas": record_value(&record), "created": false}));
    }
    match save_version(
        paths,
        store,
        session_id,
        None,
        Some((name, kind, language)),
        "",
        "agent",
        None,
        None,
        None,
    )?
    .0
    {
        SaveOutcome::Saved(version) => Ok(json!({"canvas": version, "created": true})),
        SaveOutcome::Conflict(_) => unreachable!("creating a Canvas cannot conflict"),
    }
}

pub(crate) fn update(
    paths: &Paths,
    store: &Store,
    session_id: &str,
    canvas_id: &str,
    content: &str,
    expected_head: Option<&str>,
) -> Result<Value> {
    match save_version(
        paths,
        store,
        session_id,
        Some(canvas_id),
        None,
        content,
        "agent",
        expected_head,
        None,
        None,
    )?
    .0
    {
        SaveOutcome::Saved(version) => Ok(json!({"canvas": version, "conflict": false})),
        SaveOutcome::Conflict(head) => Ok(json!({"conflict": true, "current_head": head})),
    }
}

pub(crate) fn save_user(
    paths: &Paths,
    store: &Store,
    session_id: &str,
    canvas_id: &str,
    content: &str,
    expected_head: &str,
    restored_from: Option<&str>,
    steer_run_id: Option<&str>,
    queue_followup: bool,
) -> Result<(SaveOutcome, Option<formless_protocol::MessageInfo>)> {
    save_version(
        paths,
        store,
        session_id,
        Some(canvas_id),
        None,
        content,
        "user",
        Some(expected_head),
        restored_from,
        Some(UserSave {
            steer_run_id: steer_run_id.map(str::to_owned),
            queue_followup,
        }),
    )
}

pub(crate) fn list(store: &Store, session_id: &str) -> Result<Value> {
    let records = records(store, session_id)?;
    let mut heads = std::collections::BTreeMap::<String, Record>::new();
    for record in records {
        let key = record.metadata.canvas_id.clone();
        if heads
            .get(&key)
            .is_none_or(|current| current.metadata.version < record.metadata.version)
        {
            heads.insert(key, record);
        }
    }
    let canvases = heads
        .values()
        .map(|record| record_value(record))
        .collect::<Vec<_>>();
    Ok(json!({"canvases": canvases}))
}

pub(crate) fn history(store: &Store, session_id: &str, canvas_id: &str) -> Result<Value> {
    let versions = canvas_records(store, session_id, canvas_id)?;
    let current = head(&versions).context("Canvas not found in this Session")?;
    Ok(json!({
        "canvas_id": canvas_id,
        "name": &current.metadata.name,
        "kind": &current.metadata.kind,
        "language": &current.metadata.language,
        "head_version_id": &current.artifact.id,
        "history_truncated": versions
            .first()
            .is_some_and(|record| record.metadata.version > 1),
        "versions": versions.iter().map(record_value).collect::<Vec<_>>(),
    }))
}

pub(crate) fn read_version(
    paths: &Paths,
    store: &Store,
    session_id: &str,
    canvas_id: &str,
    version_id: &str,
) -> Result<Value> {
    let record = canvas_records(store, session_id, canvas_id)?
        .into_iter()
        .find(|record| record.artifact.id == version_id)
        .context("Canvas version not found in this Session")?;
    Ok(json!({
        "version": version_info(&record),
        "content": read_content(paths, &record)?,
    }))
}

pub(crate) fn user_message(
    version: &CanvasVersionInfo,
    steer_run_id: Option<&str>,
) -> (String, String) {
    let text = format!(
        "user edited canvas '{}' at version {} — read this exact version with read_artifact before continuing",
        version.name, version.version_id
    );
    let mut meta = json!({
        "canvas_id": version.canvas_id,
        "canvas_version_id": version.version_id,
    });
    if let Some(run_id) = steer_run_id {
        meta["steer"] = json!({"run_id": run_id});
    }
    let meta = meta.to_string();
    (text, meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("formless-canvas-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> (TestDirectory, Paths, Store, String) {
        let directory = TestDirectory::new();
        let paths = Paths {
            data_dir: directory.0.clone(),
            config_dir: directory.0.clone(),
            profile: "default".into(),
        };
        let store = Store::open(&directory.0.join("state.sqlite")).unwrap();
        let session = store.create_session(Some("Canvas test".into())).unwrap().id;
        (directory, paths, store, session)
    }

    fn saved(outcome: SaveOutcome) -> CanvasVersionInfo {
        match outcome {
            SaveOutcome::Saved(version) => version,
            SaveOutcome::Conflict(head) => panic!("unexpected conflict: {head:?}"),
        }
    }

    #[test]
    fn user_edit_is_visible_to_the_next_agent_read_and_pinned_in_transcript() {
        let (_directory, paths, store, session) = fixture();
        let opened = open(&paths, &store, &session, "Plan", "markdown", None).unwrap();
        let first: CanvasVersionInfo = serde_json::from_value(opened["canvas"].clone()).unwrap();
        let (outcome, message) = save_user(
            &paths,
            &store,
            &session,
            &first.canvas_id,
            "User's revised plan",
            &first.version_id,
            None,
            None,
            false,
        )
        .unwrap();
        let edited = saved(outcome);

        let next_step = open(&paths, &store, &session, "Plan", "markdown", None).unwrap();
        assert_eq!(next_step["canvas"]["version_id"], edited.version_id);
        let read = read_version(
            &paths,
            &store,
            &session,
            &first.canvas_id,
            &edited.version_id,
        )
        .unwrap();
        assert_eq!(read["content"], "User's revised plan");
        let meta: Value = serde_json::from_str(message.unwrap().meta.as_deref().unwrap()).unwrap();
        assert_eq!(meta["canvas_id"], first.canvas_id);
        assert_eq!(meta["canvas_version_id"], edited.version_id);
    }

    #[test]
    fn canvas_listing_ignores_ordinary_and_malformed_canvas_previews() {
        let (_directory, paths, store, session) = fixture();
        let artifact_dir = paths.data_dir.join("artifacts");
        let ordinary = artifact_dir.join(format!("skill-{}.txt", uuid::Uuid::new_v4()));
        store
            .save_artifact(
                Some(&session),
                &ordinary.to_string_lossy(),
                "canvas:v1:harmless ordinary preview",
                28,
            )
            .unwrap();
        let malformed = artifact_dir.join(format!("canvas-{}.md", uuid::Uuid::new_v4()));
        store
            .save_artifact(
                Some(&session),
                &malformed.to_string_lossy(),
                "canvas:v1:harmless malformed metadata",
                31,
            )
            .unwrap();

        assert_eq!(list(&store, &session).unwrap()["canvases"], json!([]));
    }

    #[test]
    fn restoring_an_old_version_appends_a_new_head() {
        let (_directory, paths, store, session) = fixture();
        let opened = open(&paths, &store, &session, "Plan", "markdown", None).unwrap();
        let first: CanvasVersionInfo = serde_json::from_value(opened["canvas"].clone()).unwrap();
        let second = saved(
            save_user(
                &paths,
                &store,
                &session,
                &first.canvas_id,
                "second version",
                &first.version_id,
                None,
                None,
                false,
            )
            .unwrap()
            .0,
        );
        let restored = saved(
            save_user(
                &paths,
                &store,
                &session,
                &first.canvas_id,
                "ignored submitted content",
                &second.version_id,
                Some(&first.version_id),
                None,
                false,
            )
            .unwrap()
            .0,
        );

        assert_ne!(restored.version_id, first.version_id);
        assert_eq!(restored.version, 3);
        assert_eq!(
            restored.parent_version_id.as_deref(),
            Some(second.version_id.as_str())
        );
        assert_eq!(
            restored.restored_from_version_id.as_deref(),
            Some(first.version_id.as_str())
        );
        let read = read_version(
            &paths,
            &store,
            &session,
            &first.canvas_id,
            &restored.version_id,
        )
        .unwrap();
        assert_eq!(read["content"], "");
    }

    #[test]
    fn stale_user_edit_returns_the_current_head_without_appending() {
        let (_directory, paths, store, session) = fixture();
        let opened = open(&paths, &store, &session, "Plan", "markdown", None).unwrap();
        let first: CanvasVersionInfo = serde_json::from_value(opened["canvas"].clone()).unwrap();
        let second = saved(
            save_user(
                &paths,
                &store,
                &session,
                &first.canvas_id,
                "second version",
                &first.version_id,
                None,
                None,
                false,
            )
            .unwrap()
            .0,
        );

        let outcome = save_user(
            &paths,
            &store,
            &session,
            &first.canvas_id,
            "stale draft",
            &first.version_id,
            None,
            None,
            false,
        )
        .unwrap();
        let SaveOutcome::Conflict(Some(current_head)) = outcome.0 else {
            panic!("expected the current head to be returned on conflict");
        };
        assert_eq!(current_head.version_id, second.version_id);
        assert_eq!(
            history(&store, &session, &first.canvas_id).unwrap()["versions"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn artifact_gc_prunes_canvas_history_under_the_regular_artifact_quota() {
        let (_directory, paths, store, session) = fixture();
        let opened = open(&paths, &store, &session, "Plan", "markdown", None).unwrap();
        let first: CanvasVersionInfo = serde_json::from_value(opened["canvas"].clone()).unwrap();
        let second = update(
            &paths,
            &store,
            &session,
            &first.canvas_id,
            &"x".repeat(600_000),
            Some(&first.version_id),
        )
        .unwrap();
        let second: CanvasVersionInfo = serde_json::from_value(second["canvas"].clone()).unwrap();
        let third = update(
            &paths,
            &store,
            &session,
            &first.canvas_id,
            &"y".repeat(600_000),
            Some(&second.version_id),
        )
        .unwrap();
        let third: CanvasVersionInfo = serde_json::from_value(third["canvas"].clone()).unwrap();

        let removed = crate::artifacts::gc(
            &store,
            &crate::config::ArtifactsCfg {
                max_total_mb: 1,
                max_age_days: 0,
            },
        )
        .unwrap();

        assert_eq!(removed.files, 2);
        assert_eq!(removed.bytes, 600_000);
        let history = history(&store, &session, &first.canvas_id).unwrap();
        assert_eq!(history["history_truncated"], true);
        assert_eq!(history["versions"].as_array().unwrap().len(), 1);
        assert_eq!(history["versions"][0]["version_id"], third.version_id);
        assert!(read_version(
            &paths,
            &store,
            &session,
            &first.canvas_id,
            &second.version_id,
        )
        .is_err());
        let reopened = open(&paths, &store, &session, "Plan", "markdown", None).unwrap();
        assert_eq!(reopened["created"], false);
        assert_eq!(reopened["canvas"]["version_id"], third.version_id);
    }
}
