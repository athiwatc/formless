use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use formless_protocol::{
    MessageInfo, ModuleInfo, PromptProposalInfo, RegistryVersions, SearchHit, SessionInfo,
    SessionListPage, SubagentInfo, TemplateInfo, ToolInfo, ToolMetricsInfo, ToolSummary,
    ToolVersionInfo, TopicAttemptInfo, TopicFeatureInfo, TopicInfo,
};
use formless_runtime::Capabilities;
use rusqlite::{
    functions::FunctionFlags, params, params_from_iter, types::ValueRef, Connection,
    OptionalExtension,
};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::error::Error as StdError;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use unicode_normalization::UnicodeNormalization;

#[cfg(test)]
#[path = "statement_counts.rs"]
pub(crate) mod statement_counts;

#[cfg(test)]
#[path = "job_schedule_tests.rs"]
mod job_schedule_tests;

#[cfg(test)]
#[path = "pin_batch_tests.rs"]
mod pin_batch_tests;

#[cfg(test)]
#[path = "run_id_lookup_tests.rs"]
mod run_id_lookup_tests;

#[path = "storage_registry_versions.rs"]
mod registry_versions;

#[path = "tool_data_metadata.rs"]
mod tool_data_metadata;
pub(crate) use tool_data_metadata::ToolDataInputError;

#[path = "short_ids.rs"]
mod short_ids;
use short_ids::insert_short_id;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageFullError;

impl fmt::Display for StorageFullError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "disk full or storage quota exceeded; free space or increase the quota, then retry",
        )
    }
}

impl StdError for StorageFullError {}

pub(crate) fn is_storage_full_error(error: &anyhow::Error) -> bool {
    if error.is::<StorageFullError>() {
        return true;
    }
    error.chain().any(|cause| {
        if cause.is::<StorageFullError>() {
            return true;
        }
        if let Some(sqlite) = cause.downcast_ref::<rusqlite::Error>() {
            if matches!(
                sqlite,
                rusqlite::Error::SqliteFailure(failure, _)
                    if failure.code == rusqlite::ErrorCode::DiskFull
            ) {
                return true;
            }
        }
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(storage_full_io_error)
    })
}

pub(crate) fn normalize_storage_error(error: anyhow::Error) -> anyhow::Error {
    if !error.is::<StorageFullError>() && is_storage_full_error(&error) {
        error.context(StorageFullError)
    } else {
        error
    }
}

fn normalize_database_error(conn: &Connection, error: anyhow::Error) -> anyhow::Error {
    use rusqlite::ffi;

    if !is_storage_full_error(&error)
        && error.chain().any(|cause| {
            matches!(
                cause.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::SqliteFailure(failure, _))
                    if failure.extended_code == ffi::SQLITE_IOERR_WRITE
            )
        })
    {
        // SQLite can report WAL quota failures as IOERR_WRITE instead of SQLITE_FULL.
        // SAFETY: The borrowed connection is still open and cannot be shared across threads.
        let os_error = unsafe {
            let handle = conn.handle();
            (ffi::sqlite3_extended_errcode(handle) == ffi::SQLITE_IOERR_WRITE)
                .then(|| ffi::sqlite3_system_errno(handle))
        };
        if os_error
            .is_some_and(|code| storage_full_io_error(&std::io::Error::from_raw_os_error(code)))
        {
            return error.context(StorageFullError);
        }
    }
    normalize_storage_error(error)
}

pub(crate) fn storage_full_message(error: &anyhow::Error) -> Option<String> {
    is_storage_full_error(error).then(|| StorageFullError.to_string())
}

#[cfg(unix)]
fn storage_full_io_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::StorageFull
        || error
            .raw_os_error()
            .is_some_and(|code| code == libc::ENOSPC || code == libc::EDQUOT)
}

#[cfg(windows)]
fn storage_full_io_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::StorageFull
        || error
            .raw_os_error()
            .is_some_and(|code| matches!(code, 39 | 112 | 1816))
}

#[cfg(not(any(unix, windows)))]
fn storage_full_io_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::StorageFull
}

/// A usage bucket's key, provider, model, prompt, completion, cache read and
/// write tokens, reported cost, and whether the cost is explicitly unknown.
pub type GroupedUsage = (
    String,
    String,
    String,
    i64,
    i64,
    i64,
    i64,
    Option<f64>,
    bool,
);

pub(crate) type ImportedChatMessage = (String, String, Option<String>);

#[derive(Default)]
pub(crate) struct ModuleCodeSnapshot {
    pub entries: Vec<(String, String)>,
    pub incomplete: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum UserModuleEdit<'a> {
    Save(&'a ModuleInfo),
    Recover(&'a ModuleInfo),
}

impl<'a> UserModuleEdit<'a> {
    pub(crate) fn target(self) -> &'a ModuleInfo {
        match self {
            Self::Save(module) | Self::Recover(module) => module,
        }
    }
}

pub struct ImportedChat {
    pub(crate) name: String,
    pub(crate) messages: Vec<ImportedChatMessage>,
}

#[path = "storage_forecast.rs"]
mod forecast_storage;

#[path = "forecast_snapshot.rs"]
mod forecast_snapshot;

#[path = "pipeline_storage.rs"]
mod pipeline_storage;

#[path = "optimiser_attempt_schema.rs"]
mod optimiser_attempt_schema;

#[path = "storage_replay.rs"]
mod replay_storage;
pub use replay_storage::ReplaySnapshot;

#[path = "runfile_storage.rs"]
mod runfile_storage;
pub use runfile_storage::{
    RunFileAdmission, RunFileRecord, RunFileRetention, RunFileUsage, StoredRunFile,
};

#[path = "run_state_storage.rs"]
mod run_state_storage;
pub(crate) use run_state_storage::portable_plan;

#[path = "topic_storage.rs"]
mod topic_storage;

#[cfg(test)]
#[path = "topic_storage_tests.rs"]
mod topic_storage_tests;

#[path = "attachment_expiry.rs"]
mod attachment_expiry;

#[path = "recap_storage.rs"]
mod recap_storage;
pub(crate) use recap_storage::RecapRunFacts;

#[path = "forecast_report_storage.rs"]
mod forecast_report_storage;
pub(crate) use forecast_report_storage::ForecastMetricInput;

pub struct Store {
    conn: Connection,
    /// Bumped whenever stored messages change other than by appending
    /// (edit/truncate, delete), so [`ContextCache`]s know to rebuild.
    rewrites: std::sync::atomic::AtomicU64,
    // This connection's registry writes; other connections are covered by data_version.
    registry_revision: std::sync::atomic::AtomicU64,
    // Connection drops before this private directory; source files are never
    // held by a forecast reader or touched by close-time optimize.
    _forecast_snapshot: Option<forecast_snapshot::SnapshotDir>,
    pub(super) artifact_root: Option<PathBuf>,
    description_notifications: std::sync::Mutex<(Vec<formless_protocol::DescriptionReview>, bool)>,
}

#[derive(Default)]
pub(crate) struct DatabaseMaintenanceStats {
    pub checkpointed_pages: i64,
    pub page_size: i64,
    pub freelist_pages: i64,
    pub maintenance_busy: bool,
    pub truncate_attempted: bool,
    pub truncate_busy: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct CanvasArtifactRecord {
    pub id: String,
    pub path: String,
    pub preview: String,
    pub bytes: i64,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub(crate) enum ProfilePathRebase {
    Artifact {
        id: String,
        old_path: String,
        new_path: String,
    },
    Skill {
        skill_id: String,
        version: i64,
        old_path: String,
        new_path: String,
    },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ReplayItem {
    pub input: String,
    pub error: String,
    pub tag: String,
    pub recorded_success: bool,
}

#[derive(Debug, Clone)]
pub struct CandidateData {
    pub code: String,
    pub description: String,
    pub input_schema: String,
    pub output_schema: String,
    pub capabilities: Vec<String>,
    pub memory_mb: u32,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RegistryToolSummary {
    pub id: String,
    pub name: String,
    pub title: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub disabled: bool,
    pub description: String,
    pub retired: bool,
    pub current_version: i64,
    pub capabilities: Vec<String>,
    pub memory_mb: u32,
    pub invocations: i64,
    pub success: i64,
    pub failure: i64,
    pub validation_failures: i64,
    pub denied: i64,
    pub sessions: i64,
    pub success_rate: Option<f64>,
    pub needs_attention: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_used_at: Option<String>,
    pub author: String,
    pub input_schema: String,
    pub has_current_version: bool,
}

impl From<&RegistryToolSummary> for ToolSummary {
    fn from(summary: &RegistryToolSummary) -> Self {
        Self {
            id: summary.id.clone(),
            name: summary.name.clone(),
            title: summary.title.clone(),
            tags: summary.tags.clone(),
            pinned: summary.pinned,
            disabled: summary.disabled,
            description: summary.description.clone(),
            retired: summary.retired,
            current_version: summary.current_version,
            capabilities: summary.capabilities.clone(),
            memory_mb: summary.memory_mb,
            invocations: summary.invocations,
            success_rate: summary.success_rate,
            needs_attention: summary.needs_attention,
            created_at: summary.created_at.clone(),
            updated_at: summary.updated_at.clone(),
            last_used_at: summary.last_used_at.clone(),
            author: summary.author.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AttemptRecord {
    pub tool_id: String,
    pub base_version: i64,
    pub status: String,
    pub candidate: CandidateData,
}

/// Newest `*.run_unasked` audit records kept (approvals-off mode logs one
/// per sensitive call).
pub const UNASKED_KEEP: i64 = 2000;

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
#[test]
fn mcp_retirement_projection_matches_current_registry() {
    let store = Store::open_in_memory().unwrap();
    let target = r#"["mcp:peer"]"#;
    for (name, author, caps) in [
        ("z_disabled", "mcp", target),
        (
            "a_multiple",
            "mcp",
            r#"["mcp:other","mcp:peer","mcp:peer"]"#,
        ),
        ("escaped", "mcp", r#"["mcp:\u0070eer"]"#),
        ("historical", "mcp", r#"["mcp:other"]"#),
        ("case", "mcp", r#"["mcp:Peer"]"#),
        ("prefix", "mcp", r#"["mcp:peer-extra"]"#),
        ("malformed", "mcp", "["),
        ("mixed", "mcp", r#"["mcp:peer",null]"#),
        ("wrong_author", "MCP", target),
        ("wrapper", "agent", target),
        ("missing", "mcp", target),
        ("retired", "mcp", target),
    ] {
        store.ex(
            "INSERT INTO tools(id,name,name_lower,current_version,retired,disabled,created_at,updated_at)
             VALUES(?1,?1,?1,2,?2,?3,'c','u')",
            params![name, name == "retired", name == "z_disabled"],
        ).unwrap();
        for (version, author, caps) in [(1, "mcp", target), (2, author, caps)] {
            if version == 2 && name == "missing" {
                continue;
            }
            store.ex(
                "INSERT INTO tool_versions(id,tool_id,version,input_schema,output_schema,code,capabilities,author,created_at)
                 VALUES(?1,?2,?3,'{}','{}','',?4,?5,'c')",
                params![format!("{name}-{version}"), name, version, caps, author],
            ).unwrap();
        }
    }
    let expected: Vec<_> = store
        .registry_tool_summaries(false)
        .unwrap()
        .into_iter()
        .filter(|tool| tool.author == "mcp")
        .map(|tool| (tool.id, tool.capabilities))
        .collect();
    assert_eq!(store.active_mcp_tool_capabilities().unwrap(), expected);
    let retire = || crate::mcp::retire_registry_tools_for_server(&store, "peer");
    assert_eq!(retire().unwrap(), 3);
    assert_eq!(retire().unwrap(), 0);
    let retired: Vec<_> = store
        .registry_tool_summaries(true)
        .unwrap()
        .into_iter()
        .filter(|tool| tool.retired)
        .map(|tool| tool.id)
        .collect();
    assert_eq!(retired, ["a_multiple", "escaped", "retired", "z_disabled"]);
}

#[cfg(test)]
#[test]
fn tool_list_reports_the_latest_retained_start_independently_of_metadata() {
    let store = Store::open_in_memory().unwrap();
    let caps = Capabilities::parse(&[]).unwrap();
    let (tool, version) = store
        .create_tool_version(
            "usage_fixture",
            "usage fixture",
            "{}",
            "{}",
            "",
            &caps,
            64,
            "user",
        )
        .unwrap();
    let (unused, _) = store
        .create_tool_version("unused_fixture", "", "{}", "{}", "", &caps, 64, "user")
        .unwrap();
    let running = store
        .start_invocation(&tool.id, version, None, None, None, "{}")
        .unwrap();
    let older = store
        .record_invocation(
            &tool.id, version, None, None, None, "denied", "", "{}", "", "", 0, 20,
        )
        .unwrap();
    let latest = "2026-01-02T03:04:05+00:00";
    for (id, stamp) in [(&running, latest), (&older, "2026-01-01T03:04:05+00:00")] {
        store
            .conn
            .execute(
                "UPDATE invocations SET created_at=?2 WHERE id=?1",
                params![id, stamp],
            )
            .unwrap();
    }
    let rows = store.list_tools(true).unwrap();
    let used = rows.iter().find(|row| row.id == tool.id).unwrap();
    assert_eq!(used.updated_at, tool.updated_at);
    assert_eq!(used.invocations, 2);
    assert_eq!(used.last_used_at.as_deref(), Some(latest));
    assert_eq!(
        store
            .tool_last_used()
            .unwrap()
            .get(&tool.id)
            .map(String::as_str),
        Some(latest)
    );
    assert_eq!(
        rows.iter()
            .find(|row| row.id == unused.id)
            .unwrap()
            .last_used_at,
        None
    );

    let (revised, revised_version) = store
        .create_tool_version(
            "usage_fixture",
            "updated usage fixture",
            "{}",
            "{}",
            "function run() { return {}; }",
            &caps,
            64,
            "user",
        )
        .unwrap();
    assert_eq!(revised.id, tool.id);
    assert!(revised_version > version);
    assert_eq!(revised.last_used_at.as_deref(), Some(latest));
    let rolled_back = store.rollback_tool(&tool.id, version).unwrap().unwrap();
    assert_eq!(rolled_back.current_version, version);
    assert_eq!(rolled_back.last_used_at.as_deref(), Some(latest));

    store.set_needs_attention(&tool.id, true).unwrap();
    let retired = store.set_tool_retired(&tool.id, true).unwrap().unwrap();
    assert!(retired.retired && retired.needs_attention);
    assert_eq!(retired.last_used_at.as_deref(), Some(latest));
    assert_eq!(
        store
            .get_tool_current(&tool.id)
            .unwrap()
            .unwrap()
            .0
            .last_used_at
            .as_deref(),
        Some(latest)
    );
    store
        .finish_invocation(&running, &tool.id, "success", "", "", "", 1, 0)
        .unwrap();
    let pruned = store
        .list_tools(true)
        .unwrap()
        .into_iter()
        .find(|row| row.id == tool.id)
        .unwrap();
    assert_eq!(pruned.invocations, 0);
    assert_eq!(pruned.last_used_at, None);
}

#[cfg(test)]
#[test]
fn invocation_served_models_are_exposed_in_tool_detail() {
    let store = Store::open_in_memory().unwrap();
    let caps = Capabilities::parse(&[]).unwrap();
    let (tool, version) = store
        .create_tool_version(
            "served_model_fixture",
            "served model fixture",
            "{}",
            "{}",
            "",
            &caps,
            64,
            "user",
        )
        .unwrap();
    let invocation = store
        .record_invocation(
            &tool.id, version, None, None, None, "success", "", "{}", "answer", "", 1, 20,
        )
        .unwrap();
    let served = formless_protocol::ServedModelInfo {
        name: "actual-model".into(),
        via: "fallback".into(),
        requested: "requested-model".into(),
    };
    store
        .add_invocation_served_model(&invocation, &served)
        .unwrap();
    let detail = store.tool_detail(&tool.id).unwrap().unwrap();
    assert_eq!(detail.recent_calls[0].served_models, vec![served]);
}

#[cfg(test)]
#[test]
fn run_usd_lineage_requires_a_same_session_root() -> Result<()> {
    let st = Store::open_in_memory()?;
    st.conn.execute_batch(
        "INSERT INTO sessions(id,name,created_at,updated_at) VALUES
           ('s','fixture','',''),('other','other','','');
         INSERT INTO runs(id,session_id,status,created_at,updated_at,run_usd_parent_id) VALUES
           ('a','s','resumed','','',NULL),('b','s','resumed','','','a'),
           ('c','s','running','','','b'),('d','other','running','','','a');",
    )?;
    assert!(st.run_usd_ancestor_ids("branch-summary")?.is_empty());
    assert!(st.run_usd_ancestor_ids("a")?.is_empty());
    assert_eq!(st.run_usd_ancestor_ids("c")?, ["b", "a"]);
    assert!(st.run_usd_usage_rows("d").is_err());
    st.conn
        .execute("UPDATE runs SET run_usd_parent_id='b' WHERE id='a'", [])?;
    assert!(st.run_usd_usage_rows("c").is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn upgrade_paths_from_v80_v81_and_v82_preserve_data() {
    let dir = std::env::temp_dir().join(format!("fl-upgrade-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for start_version in [80i64, 81, 82] {
        let path = dir.join(format!("v{start_version}.db"));
        {
            let conn = Connection::open(&path).unwrap();
            for (target, step) in MIGRATIONS {
                if target <= start_version {
                    step(&conn).unwrap();
                }
            }
            conn.execute_batch(&format!("PRAGMA user_version={start_version};"))
                .unwrap();
            if start_version >= 81 {
                conn.execute(
                    "INSERT INTO sessions(id,name,created_at,updated_at) VALUES('s1','s1','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                    [],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO imported_session_bundles(fingerprint,session_id) VALUES('fp-1','s1')",
                    [],
                )
                .unwrap();
            }
        }
        let store = Store::open(&path).unwrap();
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION, "from v{start_version}");
        if start_version >= 81 {
            let sid: String = store
                .conn
                .query_row(
                    "SELECT session_id FROM imported_session_bundles WHERE fingerprint='fp-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(sid, "s1");
        }
        let has_col = |table: &str, col: &str| -> bool {
            let mut stmt = store
                .conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap();
            let found = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|r| r.ok())
                .any(|c| c == col);
            found
        };
        assert!(has_col("imported_session_bundles", "fingerprint"));
        assert!(has_col("jobs", "source_session_id"));
        assert!(has_col("invocations", "served_models"));
        assert!(has_col("subagents", "served_model"));
        assert!(has_col("runs", "run_usd_parent_id"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

const RUN_INSPECT_EXACT: &str = "SELECT id,session_id,status,error,steps,created_at,updated_at,
    start_message_seq,end_message_seq,
    (SELECT COUNT(*) FROM invocations WHERE run_id=runs.id)
    FROM runs WHERE id=?1";
const RUN_ID_PREFIX_RANGE: &str = "SELECT id FROM runs WHERE id>=?1 AND id<?2 ORDER BY id LIMIT 2";
const RUN_ID_PREFIX_TAIL: &str = "SELECT id FROM runs WHERE id>=?1 ORDER BY id LIMIT 2";
const RUN_ID_PREFIX_OTHER_ENCODING: &str =
    "SELECT id FROM runs WHERE substr(id,1,length(?1))=?1 LIMIT 2";

/// The exclusive upper bound for a literal prefix in SQLite's BINARY
/// ordering on Formless's UTF-8 databases. A prefix made entirely of the
/// maximum scalar has no upper bound.
fn run_id_prefix_end(prefix: &str) -> Option<String> {
    let mut upper = prefix.trim_end_matches(char::MAX).to_owned();
    let last = upper.pop()?;
    let next = if last == '\u{d7ff}' {
        '\u{e000}'
    } else {
        char::from_u32(last as u32 + 1)?
    };
    upper.push(next);
    Some(upper)
}

const SEARCH_RECENT_MESSAGES: usize = 10_000;
const RECENT_SEARCH_SQL: &str =
    "SELECT m.session_id, s.name, m.id, m.seq, m.role, m.rowid, m.created_at
     FROM messages m JOIN search_sessions s ON s.id = m.session_id AND s.deleted_at IS NULL
     ORDER BY m.created_at DESC, m.rowid DESC LIMIT ?1";

const SEARCH_READ_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) enum MessageSearchIndex {
    Words,
    Unicode,
}

#[derive(Clone, Copy, PartialEq)]
enum SearchEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

struct SearchContent<'conn>(rusqlite::blob::Blob<'conn>, SearchEncoding);

impl SearchContent<'_> {
    fn scan<T>(&self, f: impl FnOnce(&mut SearchChars<'_>) -> T) -> Result<T> {
        let mut chars = SearchChars {
            blob: &self.0,
            encoding: self.1,
            bytes: [0; SEARCH_READ_BYTES],
            offset: 0,
            start: 0,
            end: 0,
            error: None,
        };
        let out = f(&mut chars);
        match chars.error {
            Some(error) => Err(error),
            None => Ok(out),
        }
    }

    fn snippet(&self, range: std::ops::Range<usize>) -> Result<String> {
        self.scan(|chars| {
            let mut out = String::new();
            if range.start > 0 {
                out.push('…');
            }
            let mut chars = chars.skip(range.start);
            for ch in chars.by_ref().take(range.len()) {
                out.push(if ch == '\n' { ' ' } else { ch });
            }
            if chars.next().is_some() {
                out.push('…');
            }
            out
        })
    }
}

struct SearchChars<'a> {
    blob: &'a rusqlite::blob::Blob<'a>,
    encoding: SearchEncoding,
    bytes: [u8; SEARCH_READ_BYTES],
    offset: usize,
    start: usize,
    end: usize,
    error: Option<anyhow::Error>,
}

impl SearchChars<'_> {
    fn refill(&mut self) -> Result<()> {
        let len = self.blob.read_at(&mut self.bytes, self.offset)?;
        self.end = if self.encoding == SearchEncoding::Utf8 {
            match std::str::from_utf8(&self.bytes[..len]) {
                Ok(_) => len,
                Err(error)
                    if error.error_len().is_none() && self.offset + len < self.blob.len() =>
                {
                    error.valid_up_to()
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            anyhow::ensure!(len % 2 == 0, "invalid UTF-16 message content");
            if len > 0
                && self.offset + len < self.blob.len()
                && (0xd800..=0xdbff).contains(&self.utf16_unit(len - 2))
            {
                len - 2
            } else {
                len
            }
        };
        self.start = 0;
        self.offset += self.end;
        Ok(())
    }

    fn utf16_unit(&self, start: usize) -> u16 {
        let bytes = [self.bytes[start], self.bytes[start + 1]];
        if self.encoding == SearchEncoding::Utf16Le {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    }

    fn next_utf16(&mut self) -> Result<char> {
        let mut units = [self.utf16_unit(self.start), 0];
        self.start += 2;
        let len = if (0xd800..=0xdbff).contains(&units[0]) && self.start < self.end {
            units[1] = self.utf16_unit(self.start);
            self.start += 2;
            2
        } else {
            1
        };
        Ok(char::decode_utf16(units[..len].iter().copied())
            .next()
            .unwrap()?)
    }
}

impl Iterator for SearchChars<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        if self.error.is_some() {
            return None;
        }
        if self.start == self.end {
            if self.offset == self.blob.len() {
                return None;
            }
            if let Err(error) = self.refill() {
                self.error = Some(error);
                return None;
            }
        }
        if self.encoding != SearchEncoding::Utf8 {
            return match self.next_utf16() {
                Ok(ch) => Some(ch),
                Err(error) => {
                    self.error = Some(error);
                    None
                }
            };
        }
        let start = self.start;
        let byte = self.bytes[start];
        if byte.is_ascii() {
            self.start += 1;
            return Some(char::from(byte));
        }
        self.start += byte.leading_ones() as usize;
        std::str::from_utf8(&self.bytes[start..self.start])
            .ok()?
            .chars()
            .next()
    }

    fn nth(&mut self, mut n: usize) -> Option<char> {
        while n != 0 {
            let available = (self.end - self.start).min(n);
            let bytes = &self.bytes[self.start..self.start + available];
            let ascii = if self.encoding != SearchEncoding::Utf8 {
                0
            } else if bytes.is_ascii() {
                available
            } else {
                bytes.iter().position(|byte| !byte.is_ascii()).unwrap()
            };
            if ascii != 0 {
                self.start += ascii;
                n -= ascii;
            } else {
                self.next()?;
                n -= 1;
            }
        }
        self.next()
    }
}

fn matching_range(
    chars: impl Iterator<Item = (usize, char)>,
    needle: &[char],
    boundary: bool,
) -> Option<std::ops::Range<usize>> {
    if needle.is_empty() {
        return None;
    }
    let mut window = VecDeque::with_capacity(needle.len());
    let mut pending = None;
    for (index, ch) in chars {
        if let Some(found) = pending.take() {
            if !unicode_normalization::char::is_combining_mark(ch) {
                return Some(found);
            }
        }
        if window.is_empty() && ch != needle[0] {
            continue;
        }
        if window.len() == needle.len() {
            window.pop_front();
        }
        window.push_back((index, ch));
        if window.len() == needle.len()
            && window.iter().map(|&(_, ch)| ch).eq(needle.iter().copied())
        {
            let found = window[0].0..index + 1;
            if !boundary {
                return Some(found);
            }
            pending = Some(found);
        }
    }
    pending
}

fn make_snippet(content: &SearchContent<'_>, needle: &[char]) -> Result<String> {
    let found = content
        .scan(|chars| {
            matching_range(
                chars.enumerate().flat_map(|(index, ch)| {
                    let ch = if ch == '\n' { ' ' } else { ch };
                    let ascii = ch.is_ascii().then(|| (index, ch.to_ascii_lowercase()));
                    ascii.into_iter().chain(
                        (!ch.is_ascii())
                            .then(|| crate::fuzzy::fold_char(ch))
                            .into_iter()
                            .flatten()
                            .map(move |ch| (index, ch)),
                    )
                }),
                needle,
                false,
            )
        })?
        .unwrap_or(0..0);
    content.snippet(found.start.saturating_sub(40)..found.end + 60)
}

/// For multi-term searches, fit as many distinct word-prefix matches as
/// possible into 100 original characters, plus ellipses. Match from the
/// start of alphanumeric words with the app's accent-insensitive folding;
/// Han terms also match substrings within long runs.
fn is_han_char(character: char) -> bool {
    matches!(
        character as u32,
        0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x323af
    )
}

type MultiTermSnippetMatch = (usize, usize, Vec<usize>);

fn record_multi_term_snippet_matches(
    window: &mut VecDeque<MultiTermSnippetMatch>,
    end_counts: &mut BTreeMap<usize, usize>,
    counts: &mut [usize],
    covered: &mut usize,
    best: &mut (usize, Reverse<usize>, Reverse<usize>),
    budget: usize,
    start_char: usize,
    end_char: usize,
    matched: Vec<usize>,
) {
    for &id in &matched {
        *covered += usize::from(counts[id] == 0);
        counts[id] += 1;
    }
    let position = window
        .iter()
        .position(|(start, _, _)| *start > start_char)
        .unwrap_or(window.len());
    window.insert(position, (start_char, end_char, matched));
    *end_counts.entry(end_char).or_default() += 1;
    loop {
        let Some((start, _, ids)) = window.front() else {
            break;
        };
        let Some((&right_char, _)) = end_counts.last_key_value() else {
            break;
        };
        if right_char - *start <= budget && !ids.iter().all(|&id| counts[id] > 1) {
            break;
        }
        let (_, removed_end, ids) = window.pop_front().unwrap();
        for id in ids {
            counts[id] -= 1;
            *covered -= usize::from(counts[id] == 0);
        }
        let count = end_counts.get_mut(&removed_end).unwrap();
        *count -= 1;
        if *count == 0 {
            end_counts.remove(&removed_end);
        }
    }
    if let (Some(&(start, _, _)), Some((&end_char, _))) =
        (window.front(), end_counts.last_key_value())
    {
        *best = (*best).max((*covered, Reverse(end_char - start), Reverse(start)));
    }
}

fn multi_term_snippet(
    content: &SearchContent<'_>,
    terms: &HashMap<String, usize>,
) -> Result<String> {
    const BUDGET: usize = 100;
    let max_term_bytes = terms.keys().map(String::len).max().unwrap_or(0);
    let mut han_terms = HashMap::<char, Vec<(&str, usize, usize)>>::new();
    for (term, &id) in terms {
        if let Some(last) = term.chars().next_back() {
            if term.chars().all(is_han_char) {
                han_terms
                    .entry(last)
                    .or_default()
                    .push((term, id, term.chars().count()));
            }
        }
    }
    let longest_han = han_terms
        .values()
        .flatten()
        .map(|&(_, _, len)| len)
        .max()
        .unwrap_or(0);
    let mut counts = vec![0; terms.len()];
    let mut covered = 0;
    let mut window = VecDeque::new();
    let mut end_counts = BTreeMap::new();
    let mut best = (0, Reverse(0), Reverse(0));
    content.scan(|chars| {
        let mut suffix = VecDeque::with_capacity(longest_han);
        let mut word_start = None;
        let mut word = String::new();
        let mut folded = String::new();
        for (end, ch) in chars.chain(['\0']).enumerate() {
            let combining = unicode_normalization::char::is_combining_mark(ch);
            if !combining {
                if let Some(candidates) = suffix.back().and_then(|last| han_terms.get(last)) {
                    for &(term, id, len) in candidates {
                        if suffix.len() >= len
                            && suffix
                                .iter()
                                .rev()
                                .take(len)
                                .copied()
                                .eq(term.chars().rev())
                        {
                            record_multi_term_snippet_matches(
                                &mut window,
                                &mut end_counts,
                                &mut counts,
                                &mut covered,
                                &mut best,
                                BUDGET,
                                end - len,
                                end,
                                vec![id],
                            );
                        }
                    }
                }
            }
            if longest_han != 0 {
                if suffix.len() == longest_han {
                    suffix.pop_front();
                }
                suffix.push_back(ch);
            }
            let alphanumeric = ch.is_alphanumeric();
            if alphanumeric {
                word_start.get_or_insert(end);
            }
            if alphanumeric || combining {
                if word_start.is_some_and(|start| end - start < BUDGET) {
                    word.push(ch);
                }
                continue;
            }
            if let Some(start) = word_start.take() {
                if end - start <= BUDGET {
                    folded.clear();
                    let mut matched = Vec::new();
                    for key in crate::fuzzy::fold_chars(&word) {
                        if folded.len() + key.len_utf8() > max_term_bytes {
                            break;
                        }
                        folded.push(key);
                        if let Some(&id) = terms.get(&folded) {
                            matched.push(id);
                        }
                    }
                    if !matched.is_empty() {
                        record_multi_term_snippet_matches(
                            &mut window,
                            &mut end_counts,
                            &mut counts,
                            &mut covered,
                            &mut best,
                            BUDGET,
                            start,
                            end,
                            matched,
                        );
                    }
                }
                word.clear();
            }
        }
    })?;
    let (_, Reverse(width), Reverse(start)) = best;
    let from = start.saturating_sub((BUDGET - width).min(40));
    content.snippet(from..from + BUDGET)
}

/// Name of a Session nobody has named yet; auto-naming replaces it.
pub const DEFAULT_SESSION_NAME: &str = "Untitled";

const SESSION_LIST_PAGE_DEFAULT: usize = 200;
const SESSION_LIST_PAGE_MAX: usize = 200;
const SESSION_LIST_CURSOR_PREFIX: &str = "sessions:v1:";

#[derive(serde::Deserialize, serde::Serialize)]
struct SessionListCursor {
    archived: i64,
    pinned: i64,
    updated_at: String,
    id: String,
}

impl SessionListCursor {
    fn encode(session: &SessionInfo) -> String {
        let cursor = Self {
            archived: session.archived as i64,
            pinned: session.pinned as i64,
            updated_at: session.updated_at.clone(),
            id: session.id.clone(),
        };
        let payload = serde_json::to_vec(&cursor).expect("session list cursor serializes");
        format!(
            "{SESSION_LIST_CURSOR_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(payload)
        )
    }

    fn decode(cursor: &str) -> Result<Self> {
        let payload = cursor
            .strip_prefix(SESSION_LIST_CURSOR_PREFIX)
            .ok_or_else(|| anyhow!("invalid session list cursor"))?;
        let payload = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| anyhow!("invalid session list cursor"))?;
        let cursor: Self =
            serde_json::from_slice(&payload).map_err(|_| anyhow!("invalid session list cursor"))?;
        if !matches!(cursor.archived, 0 | 1)
            || !matches!(cursor.pinned, 0 | 1)
            || cursor.updated_at.is_empty()
            || cursor.id.is_empty()
        {
            return Err(anyhow!("invalid session list cursor"));
        }
        Ok(cursor)
    }
}

const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS sessions (
  id TEXT PRIMARY KEY, name TEXT NOT NULL,
  model TEXT, reasoning_effort TEXT,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS messages (
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL, role TEXT NOT NULL, content TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_messages_session_seq ON messages(session_id, seq);
CREATE TABLE IF NOT EXISTS runs (
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  status TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS checkpoints (
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  summary TEXT NOT NULL, up_to_seq INTEGER NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS audit (
  id TEXT PRIMARY KEY, actor TEXT NOT NULL, action TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
";

const SCHEMA_V2: &str = "
CREATE TABLE IF NOT EXISTS tools (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, name_lower TEXT NOT NULL UNIQUE,
  description TEXT NOT NULL DEFAULT '', retired INTEGER NOT NULL DEFAULT 0,
  current_version INTEGER NOT NULL DEFAULT 0, needs_attention INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS tool_versions (
  id TEXT PRIMARY KEY, tool_id TEXT NOT NULL REFERENCES tools(id) ON DELETE CASCADE,
  version INTEGER NOT NULL, input_schema TEXT NOT NULL, output_schema TEXT NOT NULL,
  code TEXT NOT NULL, capabilities TEXT NOT NULL DEFAULT '[]', memory_mb INTEGER NOT NULL DEFAULT 256,
  author TEXT NOT NULL DEFAULT 'agent', created_at TEXT NOT NULL, UNIQUE(tool_id, version));
CREATE TABLE IF NOT EXISTS invocations (
  id TEXT PRIMARY KEY, tool_id TEXT NOT NULL REFERENCES tools(id) ON DELETE CASCADE,
  version INTEGER NOT NULL, session_id TEXT, run_id TEXT, parent_id TEXT,
  status TEXT NOT NULL, tag TEXT NOT NULL DEFAULT '', input TEXT NOT NULL DEFAULT '',
  output TEXT NOT NULL DEFAULT '', error TEXT NOT NULL DEFAULT '', duration_ms INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_inv_tool ON invocations(tool_id, version, created_at);
CREATE TABLE IF NOT EXISTS approvals (
  tool_id TEXT PRIMARY KEY REFERENCES tools(id) ON DELETE CASCADE,
  capabilities TEXT NOT NULL DEFAULT '[]', memory_mb INTEGER NOT NULL DEFAULT 256, approved_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS artifacts (
  id TEXT PRIMARY KEY, session_id TEXT, path TEXT NOT NULL, preview TEXT NOT NULL DEFAULT '',
  bytes INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);
";

const SCHEMA_V3: &str = "
CREATE TABLE IF NOT EXISTS optimiser_attempts (
  id TEXT PRIMARY KEY, tool_id TEXT NOT NULL REFERENCES tools(id) ON DELETE CASCADE,
  base_version INTEGER NOT NULL, status TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '',
  candidate_code TEXT NOT NULL DEFAULT '', candidate_description TEXT NOT NULL DEFAULT '',
  candidate_input_schema TEXT NOT NULL DEFAULT '{}', candidate_output_schema TEXT NOT NULL DEFAULT '{}',
  candidate_capabilities TEXT NOT NULL DEFAULT '[]', candidate_memory_mb INTEGER NOT NULL DEFAULT 256,
  candidate_score REAL, baseline_score REAL, replay_total INTEGER NOT NULL DEFAULT 0,
  regressions INTEGER NOT NULL DEFAULT 0, est_tokens INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_attempts_tool ON optimiser_attempts(tool_id, created_at);
";

const SCHEMA_V4: &str = "
CREATE TABLE IF NOT EXISTS modules (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, name_lower TEXT NOT NULL UNIQUE,
  description TEXT NOT NULL DEFAULT '', retired INTEGER NOT NULL DEFAULT 0,
  current_version INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS module_versions (
  id TEXT PRIMARY KEY, module_id TEXT NOT NULL REFERENCES modules(id) ON DELETE CASCADE,
  version INTEGER NOT NULL, code TEXT NOT NULL,
  author TEXT NOT NULL DEFAULT 'agent', created_at TEXT NOT NULL, UNIQUE(module_id, version));
";

const SCHEMA_V5: &str = "
CREATE TABLE IF NOT EXISTS prompt_proposals (
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, content TEXT NOT NULL,
  rationale TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'proposed',
  baseline_score REAL, candidate_score REAL, eval_total INTEGER NOT NULL DEFAULT 0,
  est_tokens INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL, applied_at TEXT);
CREATE INDEX IF NOT EXISTS idx_proposals_status ON prompt_proposals(status, created_at);
";

const SCHEMA_V6: &str = "
CREATE TABLE IF NOT EXISTS model_stats (
  model TEXT PRIMARY KEY, successes INTEGER NOT NULL DEFAULT 0,
  failures INTEGER NOT NULL DEFAULT 0, total_ms INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL);
";

const SCHEMA_V7: &str = "
CREATE TABLE IF NOT EXISTS session_tools (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  tool_id TEXT NOT NULL REFERENCES tools(id) ON DELETE CASCADE,
  source TEXT NOT NULL DEFAULT 'found', loaded_at TEXT NOT NULL,
  PRIMARY KEY (session_id, tool_id));
";

const SCHEMA_V8: &str = "
CREATE TABLE IF NOT EXISTS queued_messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  content TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_queued_session ON queued_messages(session_id, id);
";

const SCHEMA_V9: &str = "
CREATE TABLE IF NOT EXISTS pending_handles (
  handle TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  tool_name TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'pending',
  created_at TEXT NOT NULL);
";

const SCHEMA_V10: &str = "
CREATE TABLE IF NOT EXISTS subagents (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  run_id TEXT NOT NULL, task TEXT NOT NULL, depth INTEGER NOT NULL,
  status TEXT NOT NULL, steps INTEGER NOT NULL DEFAULT 0, result TEXT,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_subagents_session ON subagents(session_id, created_at);
CREATE TABLE IF NOT EXISTS subagent_messages (
  subagent_id TEXT NOT NULL REFERENCES subagents(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL, message TEXT NOT NULL,
  PRIMARY KEY (subagent_id, seq));
";

const SCHEMA_V11: &str = "
CREATE TABLE IF NOT EXISTS run_usage (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  run_id TEXT NOT NULL, model TEXT NOT NULL,
  prompt_tokens INTEGER NOT NULL, completion_tokens INTEGER NOT NULL,
  reasoning_tokens INTEGER NOT NULL, cached_tokens INTEGER NOT NULL,
  created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_run_usage_session ON run_usage(session_id, created_at);
CREATE INDEX IF NOT EXISTS idx_run_usage_run ON run_usage(run_id);
";

/// Metadata-only Skill projection for internal callers that do not use metrics.
#[derive(Debug, PartialEq)]
pub(crate) struct SkillSummary {
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub retired: bool,
}

/// Tool definitions as a Session last listed them (pinned for the prompt
/// cache until that Session refreshes them).
/// Columns for [`Store::row_skill`]: the row plus usage metrics.
const SKILL_COLS: &str = "s.*,
  (SELECT COUNT(*) FROM skill_loads l WHERE l.skill_id=s.id) AS loads,
  (SELECT COUNT(DISTINCT NULLIF(l.run_id,'')) FROM skill_loads l WHERE l.skill_id=s.id) AS runs,
  (SELECT COUNT(DISTINCT l.run_id) FROM skill_loads l JOIN runs r ON r.id=l.run_id
     WHERE l.skill_id=s.id AND r.status='completed' AND r.followup='') AS runs_completed";

const SCHEMA_V16: &str = "
CREATE TABLE IF NOT EXISTS skills (
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, description TEXT NOT NULL,
  current_version INTEGER NOT NULL, enabled INTEGER NOT NULL DEFAULT 0,
  source TEXT NOT NULL DEFAULT '', author TEXT NOT NULL DEFAULT 'user',
  has_scripts INTEGER NOT NULL DEFAULT 0, retired INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS skill_versions (
  skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
  version INTEGER NOT NULL, path TEXT NOT NULL, created_at TEXT NOT NULL,
  PRIMARY KEY (skill_id, version));
CREATE TABLE IF NOT EXISTS skill_loads (
  skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
  session_id TEXT, run_id TEXT, created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_skill_loads ON skill_loads(skill_id, created_at);
";

/// User memory (SPEC §7.11).
const SCHEMA_V17: &str = "
CREATE TABLE IF NOT EXISTS memories (
  id TEXT PRIMARY KEY, text TEXT NOT NULL, dedup_key TEXT NOT NULL,
  scope TEXT NOT NULL DEFAULT 'global', author TEXT NOT NULL DEFAULT 'agent',
  session_id TEXT, enabled INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL, last_used TEXT);
CREATE UNIQUE INDEX IF NOT EXISTS idx_memories_dedup ON memories(scope, dedup_key);
";

/// Tool key-value store (SPEC §7.4 `store`).
const SCHEMA_V23: &str = "
CREATE TABLE IF NOT EXISTS tool_kv (
  namespace TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
  updated_at TEXT NOT NULL, PRIMARY KEY (namespace, key));
";

// Count existing data once and keep the profile admission check independent
// of the number of keys. A rollback reverts both the payload and its charge.
const SCHEMA_V85_TOOL_STORE_USAGE: &str = "
CREATE TABLE IF NOT EXISTS tool_store_profile_usage (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  bytes INTEGER NOT NULL CHECK(bytes>=0));
INSERT OR IGNORE INTO tool_store_profile_usage
  SELECT 1, COALESCE(SUM(formless_utf8_bytes(namespace)+formless_utf8_bytes(key)+formless_utf8_bytes(value)),0)
  FROM tool_kv WHERE namespace NOT GLOB 'harness:*';
CREATE TRIGGER IF NOT EXISTS tool_store_usage_insert AFTER INSERT ON tool_kv
WHEN new.namespace NOT GLOB 'harness:*'
BEGIN
  UPDATE tool_store_profile_usage
    SET bytes=bytes+formless_utf8_bytes(new.namespace)+formless_utf8_bytes(new.key)+formless_utf8_bytes(new.value);
END;
CREATE TRIGGER IF NOT EXISTS tool_store_usage_delete AFTER DELETE ON tool_kv
WHEN old.namespace NOT GLOB 'harness:*'
BEGIN
  UPDATE tool_store_profile_usage
    SET bytes=bytes-formless_utf8_bytes(old.namespace)-formless_utf8_bytes(old.key)-formless_utf8_bytes(old.value);
END;
CREATE TRIGGER IF NOT EXISTS tool_store_usage_update AFTER UPDATE OF namespace, key, value ON tool_kv
WHEN old.namespace NOT GLOB 'harness:*' OR new.namespace NOT GLOB 'harness:*'
BEGIN
  UPDATE tool_store_profile_usage SET bytes=bytes
    - CASE WHEN old.namespace NOT GLOB 'harness:*'
           THEN formless_utf8_bytes(old.namespace)+formless_utf8_bytes(old.key)+formless_utf8_bytes(old.value) ELSE 0 END
    + CASE WHEN new.namespace NOT GLOB 'harness:*'
           THEN formless_utf8_bytes(new.namespace)+formless_utf8_bytes(new.key)+formless_utf8_bytes(new.value) ELSE 0 END;
END;
";

/// Preserve only links whose two endpoints still exist on upgrade.
const SCHEMA_V88_RUN_MEMORIES: &str = "
CREATE TABLE run_memories_new (
  run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
  PRIMARY KEY (run_id, memory_id));
INSERT INTO run_memories_new(run_id,memory_id)
  SELECT rm.run_id, rm.memory_id FROM run_memories rm
  JOIN runs r ON r.id=rm.run_id JOIN memories m ON m.id=rm.memory_id;
DROP TABLE run_memories;
ALTER TABLE run_memories_new RENAME TO run_memories;
CREATE INDEX idx_run_memories_memory ON run_memories(memory_id);
";

/// Full-text index over message content (SPEC §5.1 search), kept in step
/// with `messages` by triggers and backfilled once.
/// Orchestration scripts (SPEC §7.12). Nested Invocations link to theirs
/// through `parent_id` = "script:<id>".
const SCHEMA_V28: &str = "
CREATE TABLE IF NOT EXISTS scripts (
  id TEXT PRIMARY KEY, session_id TEXT, run_id TEXT, hash TEXT NOT NULL,
  source TEXT NOT NULL, uses TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL,
  error TEXT NOT NULL DEFAULT '', duration_ms INTEGER NOT NULL DEFAULT 0,
  saved_tool TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_scripts_hash ON scripts(hash, session_id);
";

const SCHEMA_V24: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
  content, content='messages', content_rowid='rowid',
  tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER IF NOT EXISTS messages_fts_ai AFTER INSERT ON messages BEGIN
  INSERT INTO messages_fts(rowid, content) VALUES (new.rowid, new.content);
END;
CREATE TRIGGER IF NOT EXISTS messages_fts_ad AFTER DELETE ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, content) VALUES ('delete', old.rowid, old.content);
END;
CREATE TRIGGER IF NOT EXISTS messages_fts_au AFTER UPDATE OF content ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, content) VALUES ('delete', old.rowid, old.content);
  INSERT INTO messages_fts(rowid, content) VALUES (new.rowid, new.content);
END;
INSERT INTO messages_fts(messages_fts) VALUES ('rebuild');
";

/// Largest stored value (JSON bytes) and namespace total.
pub const KV_MAX_VALUE: usize = 64 * 1024;
pub const KV_MAX_NAMESPACE: i64 = 5 * 1024 * 1024;

/// Token use of one model: (model, prompt, completion, cached,
/// provider-reported USD when every request reported one).
/// (provider, model, prompt, completion, cached, cache-write, reported cost, unknown native cost).
/// Separate cost-basis groups preserve reported-cost precedence in mixed rows.
pub type ModelUsage = (String, String, i64, i64, i64, i64, Option<f64>, bool);

/// Scheduled jobs (SPEC §9.7).
const SCHEMA_V22: &str = "
CREATE TABLE IF NOT EXISTS jobs (
  id TEXT PRIMARY KEY, prompt TEXT NOT NULL, session_id TEXT,
  cron TEXT, next_run TEXT, last_run TEXT, last_status TEXT NOT NULL DEFAULT '',
  enabled INTEGER NOT NULL DEFAULT 1, approved INTEGER NOT NULL DEFAULT 0,
  author TEXT NOT NULL DEFAULT 'user', created_at TEXT NOT NULL);
";

/// Built-in calls, without payloads (SPEC §8.8).
const SCHEMA_V20: &str = "
CREATE TABLE IF NOT EXISTS builtin_calls (
  name TEXT NOT NULL, session_id TEXT, run_id TEXT, ok INTEGER NOT NULL,
  kind TEXT NOT NULL DEFAULT '', duration_ms INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_builtin_calls ON builtin_calls(name, created_at);
CREATE INDEX IF NOT EXISTS idx_builtin_calls_run ON builtin_calls(run_id);
";

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelStat {
    pub model: String,
    pub successes: i64,
    pub failures: i64,
    pub total_ms: i64,
}

impl ModelStat {
    pub fn samples(&self) -> i64 {
        self.successes + self.failures
    }
    pub fn success_rate(&self) -> Option<f64> {
        let n = self.samples();
        (n > 0).then_some(self.successes as f64 / n as f64)
    }
    pub fn avg_ms(&self) -> Option<f64> {
        let n = self.samples();
        (n > 0).then_some(self.total_ms as f64 / n as f64)
    }
}

/// Per-Session summary columns for the Sessions list. They live on the
/// Session row itself (`message_count`, `preview`, `last_run_status`,
/// schema v39) and triggers on `messages`/`runs` keep them true, so the
/// list is one scan instead of three correlated subqueries per Session.
const SESSION_SUMMARY: &str = "s.*";

// These indexes are rebuilt from existing rows and change no record layout.
// Install them on writable opens without accepting a new schema stamp.
const DERIVED_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS idx_sessions_catalog_order
    ON sessions(archived, pinned DESC, updated_at DESC, id)
    WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_messages_created ON messages(created_at);
    CREATE INDEX IF NOT EXISTS idx_checkpoints_session ON checkpoints(session_id, up_to_seq);
    CREATE INDEX IF NOT EXISTS idx_run_usage_created ON run_usage(created_at);
    CREATE INDEX IF NOT EXISTS idx_inv_replay_recent ON invocations(tool_id)
        WHERE status IN ('success','failure');
";

const RUN_MEMORIES_SQL: &str = "SELECT m.* FROM run_memories rm
    JOIN memories m ON m.id=rm.memory_id WHERE rm.run_id=?1
    ORDER BY m.scope, m.created_at, m.rowid";
const RUN_MEMORY_COUNT_SQL: &str = "SELECT COUNT(*) FROM run_memories WHERE run_id=?1";

const LATEST_CHECKPOINT_SQL: &str = "SELECT id, summary, up_to_seq FROM checkpoints
     WHERE session_id=?1 ORDER BY up_to_seq DESC, rowid DESC LIMIT 1";

fn usage_by_model_sql(bounded: bool) -> String {
    let filter = if bounded {
        "WHERE created_at >= ?1"
    } else {
        ""
    };
    format!(
        "SELECT model, SUM(prompt_tokens), SUM(completion_tokens), SUM(cached_tokens)
         FROM run_usage {filter} GROUP BY model"
    )
}

fn grouped_usage_sql(by: &str, bounded: bool, utc_offset_minutes: Option<i32>) -> String {
    let shifted_day =
        utc_offset_minutes.map(|offset| format!("date(u.created_at, '{offset:+} minutes')"));
    let key = match by {
        "model" => "u.model",
        "provider" => "CASE u.provider WHEN '' THEN 'default' ELSE u.provider END",
        "purpose" => "u.source",
        "session" => "u.session_id",
        "role" => "COALESCE(r.role, 'main')",
        _ => shifted_day
            .as_deref()
            .unwrap_or("substr(u.created_at, 1, 10)"),
    };
    // Usage records a Run, not a task. Resolve at most one unambiguous
    // role per Run before joining, so repeated tasks never multiply charges.
    let role_join = if by == "role" {
        // Only group tasks for Runs in the requested usage window. Filter
        // by Run ID, not task time: a Run may straddle the cutoff.
        let in_range = if bounded {
            "AND run_id IN (SELECT run_id FROM run_usage WHERE created_at >= ?1)"
        } else {
            ""
        };
        format!(
            "LEFT JOIN (
               SELECT run_id, MIN(role) AS role FROM task_stats
               WHERE run_id <> '' {in_range}
               GROUP BY run_id HAVING MIN(role) = MAX(role) AND MIN(role) <> ''
             ) r ON r.run_id = u.run_id"
        )
    } else {
        String::new()
    };
    let (label, order) = if by == "session" {
        (
            "COALESCE((SELECT s.name FROM sessions s WHERE s.id=u.session_id), u.session_id)",
            // Keep alphabetical labels on token-count ties. The ID
            // makes buckets with an identical label stay contiguous.
            "10, 1",
        )
    } else {
        ("NULL", "1")
    };
    let filter = if bounded {
        "WHERE u.created_at >= ?1"
    } else {
        ""
    };
    format!(
        "SELECT {key}, u.provider, u.model, SUM(u.prompt_tokens), SUM(u.completion_tokens),
           SUM(u.cached_tokens), SUM(u.cache_write_tokens),
           CASE WHEN COUNT(u.cost)=COUNT(*) THEN SUM(u.cost) END, MAX(u.cost_unknown), {label}
         FROM run_usage u
         {role_join}
         {filter}
         GROUP BY 1, 2, 3, (u.cost IS NULL), u.cost_unknown ORDER BY {order}"
    )
}

#[cfg(test)]
#[test]
fn role_usage_counts_each_request_once_even_when_tasks_share_a_run() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(None).unwrap().id;
    // Sub-agents finish before the primary. Task costs cannot be inferred
    // from their order or model: all of these calls used the same model.
    for (run, role, hash) in [
        ("mixed", "scout", "first"),
        ("mixed", "critic", "second"),
        ("mixed", "planner", ""),
        ("same", "scout", "first"),
        ("same", "scout", ""),
        ("blank", "", ""),
    ] {
        store
            .record_task(role, "m", &session, run, hash, 0, 0, 1, "completed")
            .unwrap();
    }
    for (run, source, prompt_tokens) in [
        ("mixed", "run", 10),
        ("mixed", "agent", 20),
        ("mixed", "agent", 30),
        ("same", "run", 40),
        ("legacy", "run", 50), // predates task stats
        ("blank", "run", 60),
    ] {
        let usage = crate::provider::Usage {
            prompt_tokens,
            completion_tokens: 3,
            cached_tokens: 2,
            cache_write_tokens: 1,
            cost: Some(0.125),
            ..Default::default()
        };
        store
            .record_usage_from(&session, run, "m", &usage, source)
            .unwrap();
    }

    let roles = store.usage_grouped(None, "role").unwrap();
    // Exercise the chart's bounded reader under a different scan order.
    store
        .conn
        .execute_batch("PRAGMA reverse_unordered_selects = ON")
        .unwrap();
    let labeled = store
        .usage_grouped_with_labels(Some("1970-01-01T00:00:00Z"), "role", Some(420))
        .unwrap();
    assert_eq!(
        labeled,
        roles
            .iter()
            .cloned()
            .map(|row| (row, None))
            .collect::<Vec<_>>()
    );

    let totals: Vec<_> = roles
        .iter()
        .map(|(role, _, _, p, c, cached, written, cost, _)| {
            (role.as_str(), *p, *c, *cached, *written, cost.unwrap())
        })
        .collect();
    assert_eq!(
        totals,
        [
            ("main", 170, 15, 10, 5, 0.625),
            ("scout", 40, 3, 2, 1, 0.125)
        ]
    );

    let (ledger, _) = store.usage_rows(None, None).unwrap();
    assert_eq!(ledger.len(), 1);
    let (_, _, prompt, completion, cached, written, cost, _) = ledger[0];
    let (a, b) = (totals[0], totals[1]);
    assert_eq!(
        (a.1 + b.1, a.2 + b.2, a.3 + b.3, a.4 + b.4, a.5 + b.5),
        (prompt, completion, cached, written, cost.unwrap())
    );
}

#[cfg(test)]
#[test]
fn checkpoint_and_usage_range_queries_use_their_indexes() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(Some("fixture".into())).unwrap().id;
    store
        .conn
        .execute(
            "WITH RECURSIVE fixture(n) AS (
           SELECT 1 UNION ALL SELECT n + 1 FROM fixture WHERE n < 2000
         )
         INSERT INTO run_usage (session_id, run_id, model, prompt_tokens, completion_tokens,
                                reasoning_tokens, cached_tokens, created_at, source, provider)
         SELECT ?1, printf('run-%d', n), 'model', 1, 2, 0, 0,
                printf('2026-01-%02dT00:00:00Z', n % 28 + 1), 'run', ''
         FROM fixture",
            params![session],
        )
        .unwrap();
    store
        .conn
        .execute(
            "WITH RECURSIVE fixture(n) AS (
           SELECT 1 UNION ALL SELECT n + 1 FROM fixture WHERE n < 200
         )
         INSERT INTO checkpoints (id, session_id, summary, up_to_seq, created_at)
         SELECT printf('fixture-%d', n), ?1, 'old', n, '2026-01-01T00:00:00Z' FROM fixture",
            params![session],
        )
        .unwrap();
    // 1,929 Runs have no usage in the last day. Even the 71 in range
    // have task history before the cutoff, which must still inform roles.
    store
        .conn
        .execute_batch(
            "INSERT INTO task_stats (id, role, model, session_id, run_id, task_hash,
                                     ms, tokens, turns, outcome, created_at)
             SELECT run_id, 'scout', model, session_id, run_id, '', 1, 3, 1,
                    'completed', '2025-12-31T00:00:00Z' FROM run_usage",
        )
        .unwrap();
    let newest = store.save_checkpoint(&session, "newest", 200).unwrap();
    let plan = |sql: &str, param: &str| {
        let mut stmt = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let plan = stmt
            .query_map([param], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        plan.join("\n")
    };
    let checkpoint_plan = plan(LATEST_CHECKPOINT_SQL, &session);
    assert!(
        checkpoint_plan.contains("USING INDEX idx_checkpoints_session"),
        "{checkpoint_plan}"
    );
    assert!(
        !checkpoint_plan.contains("TEMP B-TREE"),
        "{checkpoint_plan}"
    );
    let latest = store.latest_checkpoint_record(&session).unwrap().unwrap();
    assert_eq!(latest, (newest, "newest".into(), 200));

    let since = "2026-01-28T00:00:00Z";
    let range_search = "USING INDEX idx_run_usage_created (created_at>?)";
    let check_range = |sql: &str| {
        let usage_plan = plan(sql, since);
        assert!(usage_plan.contains(range_search), "{usage_plan}");
        usage_plan
    };
    check_range(&usage_by_model_sql(true));
    for group in ["model", "provider", "purpose", "session", "role", "day"] {
        let usage_plan = check_range(&grouped_usage_sql(group, true, None));
        if group == "role" {
            // Both the candidate Runs and the reported requests use the
            // cutoff index. Never scan task history per request.
            assert_eq!(usage_plan.matches(range_search).count(), 2, "{usage_plan}");
            assert!(!usage_plan.contains("CORRELATED"), "{usage_plan}");
        }
    }
    let roles = store.usage_grouped(Some(since), "role").unwrap();
    assert_eq!(roles.len(), 1);
    assert_eq!(
        (roles[0].0.as_str(), roles[0].3, roles[0].4),
        ("scout", 71, 142)
    );
    assert_eq!(
        store.usage_by_model(None).unwrap()["model"],
        (2000, 4000, 0)
    );
    assert_eq!(
        store.usage_by_model(Some(since)).unwrap()["model"],
        (71, 142, 0)
    );
    assert_eq!(
        store.usage_grouped(Some(since), "model").unwrap(),
        [(
            "model".into(),
            "".into(),
            "model".into(),
            71,
            142,
            0,
            0,
            None,
            false
        )]
    );
}

fn run_duration_ms(created: &str, updated: &str) -> i64 {
    match (
        chrono::DateTime::parse_from_rfc3339(created),
        chrono::DateTime::parse_from_rfc3339(updated),
    ) {
        (Ok(start), Ok(end)) => (end - start).num_milliseconds().max(0),
        _ => 0,
    }
}

#[cfg(test)]
#[test]
fn provider_step_accounting_rolls_back_when_model_event_write_fails() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(None).unwrap();
    let run = store.create_run(&session.id).unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER reject_event BEFORE INSERT ON model_events
         BEGIN SELECT RAISE(ABORT, 'injected accounting failure'); END;",
        )
        .unwrap();
    assert!(store.record_successful_step(&run, "fixture", 7).is_err());
    assert_eq!(store.run_steps(&run).unwrap(), 0);
    assert!(store.list_model_stats().unwrap().is_empty());
    store
        .conn
        .execute_batch("DROP TRIGGER reject_event;")
        .unwrap();
    store.record_successful_step(&run, "fixture", 7).unwrap();
    assert_eq!(store.run_steps(&run).unwrap(), 1);
    assert_eq!(store.list_model_stats().unwrap()[0].successes, 1);

    store
        .conn
        .execute("UPDATE runs SET steps='unreadable' WHERE id=?1", [&run])
        .unwrap();
    assert!(store.run_steps(&run).is_err());
    assert!(store.run_steps("missing-run").is_err());
}

/// Schema version this build writes (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 90;

#[path = "topic_context.rs"]
mod topic_context;

#[path = "topic_schema_v72.rs"]
mod topic_schema_v72;

#[cfg(test)]
#[path = "topic_schema_v72_tests.rs"]
mod topic_schema_v72_tests;

const SCHEMA_V71: &str = "
CREATE TABLE IF NOT EXISTS profile_metadata (key TEXT PRIMARY KEY,value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS topics (
 id TEXT PRIMARY KEY,name TEXT NOT NULL,parent_topic_id TEXT REFERENCES topics(id) ON DELETE CASCADE,
 workspace TEXT,workspace_kind TEXT NOT NULL,
 base_revision TEXT,outline TEXT NOT NULL DEFAULT '[]',
 source_session_id TEXT NOT NULL,
 topic_session_id TEXT REFERENCES sessions(id) ON DELETE CASCADE,status TEXT NOT NULL,
 redirect_message_id TEXT,rejection_reason TEXT,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_topics_status_updated ON topics(status,updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_topics_parent ON topics(parent_topic_id);
CREATE TABLE IF NOT EXISTS topic_repo_locks (
 workspace TEXT PRIMARY KEY,topic_id TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,acquired_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS topic_source_messages (
 topic_id TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,source_session_id TEXT NOT NULL,
 message_id TEXT NOT NULL,source_seq INTEGER NOT NULL,source_content TEXT NOT NULL,
 source_content_hash TEXT NOT NULL,moved_at TEXT,PRIMARY KEY(topic_id,message_id));
CREATE TABLE IF NOT EXISTS topic_features (
 id TEXT PRIMARY KEY,topic_id TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
 source_message_id TEXT NOT NULL,source_seq INTEGER NOT NULL,request TEXT NOT NULL,status TEXT NOT NULL,
 active_attempt_id TEXT,outputs TEXT NOT NULL DEFAULT '[]',attempt_count INTEGER NOT NULL DEFAULT 0,
 detail TEXT,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_topic_features_status ON topic_features(topic_id,status,source_seq);
CREATE TABLE IF NOT EXISTS topic_attempts (
 id TEXT PRIMARY KEY,topic_id TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
 feature_id TEXT NOT NULL REFERENCES topic_features(id) ON DELETE CASCADE,step_title TEXT NOT NULL,
 access TEXT NOT NULL,harness_kind TEXT NOT NULL,model TEXT,acp_agent TEXT,inputs TEXT NOT NULL DEFAULT '[]',
 outputs TEXT NOT NULL DEFAULT '[]',summary TEXT,status TEXT NOT NULL,
 conversation_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
 capability_hash TEXT NOT NULL,worktree_path TEXT,outputs_dir TEXT,harness_session_id TEXT,child_pid INTEGER,
 detail TEXT,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_topic_attempts_feature ON topic_attempts(feature_id,created_at);
";

fn migrate_v71(c: &Connection) -> Result<()> {
    add_column(c, "sessions", "parent_session_id TEXT")?;
    add_column(c, "sessions", "session_kind TEXT NOT NULL DEFAULT 'chat'")?;
    add_column(c, "sessions", "topic_id TEXT")?;
    add_column(c, "sessions", "topic_attempt_id TEXT")?;
    add_column(c, "sessions", "harness_kind TEXT")?;
    c.execute_batch("CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id, session_kind);")?;
    c.execute_batch(SCHEMA_V71)?;
    Ok(())
}

fn unsupported_preview_schema(version: i64) -> bool {
    matches!(version, 68 | 69)
}

/// Add a column, tolerating only "it already exists" (a step that was
/// partly applied by an older build); every other error is real.
fn add_column(conn: &Connection, table: &str, column_def: &str) -> Result<()> {
    match conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column_def}"), []) {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("duplicate column name") => Ok(()),
        Err(e) => Err(e).with_context(|| format!("add column {table}.{column_def}")),
    }
}

/// Indexes the query plans were missing (found with `EXPLAIN QUERY PLAN`
/// against a real database): `list_sessions` scanned `runs` once per
/// Session row, `attribute_step_tokens`/`run_metrics_for` scanned
/// `invocations` per call, and the daemon's orphan sweep scanned it at
/// startup.
const SCHEMA_V39_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS idx_runs_session ON runs(session_id, created_at);
CREATE INDEX IF NOT EXISTS idx_inv_run ON invocations(run_id);
CREATE INDEX IF NOT EXISTS idx_inv_session ON invocations(session_id, tool_id);
CREATE INDEX IF NOT EXISTS idx_inv_running ON invocations(tool_id) WHERE status='running';
CREATE INDEX IF NOT EXISTS idx_artifacts_session ON artifacts(session_id);
CREATE INDEX IF NOT EXISTS idx_audit_created ON audit(created_at);
";

/// Triggers that keep `sessions.message_count`, `sessions.preview` and
/// `sessions.last_run_status` true, so the Sessions list reads them
/// instead of counting messages per row (measured 0.47 ms -> 0.07 ms for
/// 27 Sessions on the reference database; a message append pays ~0.07 ms
/// for the trigger, which the write-side PRAGMA wins back several times
/// over).
const SCHEMA_V39_TRIGGERS: &str = "
CREATE TRIGGER IF NOT EXISTS sessions_msg_ai AFTER INSERT ON messages BEGIN
  UPDATE sessions SET message_count = message_count + 1,
    preview = CASE WHEN new.role='user' THEN substr(new.content,1,2000) ELSE preview END
  WHERE id = new.session_id;
END;
CREATE TRIGGER IF NOT EXISTS sessions_msg_ad AFTER DELETE ON messages BEGIN
  UPDATE sessions SET message_count = message_count - 1,
    preview = CASE
      WHEN old.role='user' AND NOT EXISTS (
        SELECT 1 FROM messages WHERE session_id=old.session_id AND role='user' AND seq > old.seq)
      THEN (SELECT substr(content,1,2000) FROM messages WHERE session_id=old.session_id AND role='user' ORDER BY seq DESC LIMIT 1)
      ELSE preview END
  WHERE id = old.session_id;
END;
CREATE TRIGGER IF NOT EXISTS sessions_msg_au AFTER UPDATE OF content ON messages BEGIN
  UPDATE sessions SET
    preview = (SELECT substr(content,1,2000) FROM messages WHERE session_id=old.session_id AND role='user' ORDER BY seq DESC LIMIT 1)
  WHERE id = old.session_id AND old.role='user';
END;
CREATE TRIGGER IF NOT EXISTS sessions_run_ai AFTER INSERT ON runs BEGIN
  UPDATE sessions SET last_run_status = new.status WHERE id = new.session_id;
END;
CREATE TRIGGER IF NOT EXISTS sessions_run_au AFTER UPDATE OF status ON runs BEGIN
  UPDATE sessions SET last_run_status = (
    SELECT status FROM runs WHERE session_id=new.session_id ORDER BY created_at DESC, rowid DESC LIMIT 1)
  WHERE id = new.session_id;
END;
";

/// v39: indexes, then the denormalised Session summary backfilled from the
/// existing rows before its triggers take over.
fn migrate_v39(c: &Connection) -> Result<()> {
    c.execute_batch(SCHEMA_V39_INDEXES)?;
    add_column(c, "sessions", "message_count INTEGER NOT NULL DEFAULT 0")?;
    add_column(c, "sessions", "preview TEXT")?;
    add_column(c, "sessions", "last_run_status TEXT")?;
    c.execute_batch(
        "UPDATE sessions SET
           message_count = (SELECT COUNT(*) FROM messages m WHERE m.session_id=sessions.id),
           preview = (SELECT substr(content,1,2000) FROM messages m
                        WHERE m.session_id=sessions.id AND m.role='user'
                        ORDER BY m.seq DESC LIMIT 1),
           last_run_status = (SELECT status FROM runs r WHERE r.session_id=sessions.id
                                ORDER BY r.created_at DESC, r.rowid DESC LIMIT 1);",
    )?;
    c.execute_batch(SCHEMA_V39_TRIGGERS)?;
    Ok(())
}

type MigrationStep = fn(&Connection) -> Result<()>;

const SCHEMA_V79: &str = r#"
CREATE TABLE IF NOT EXISTS tool_invocation_summary (
  tool_id TEXT PRIMARY KEY REFERENCES tools(id) ON DELETE CASCADE,
  total INTEGER NOT NULL DEFAULT 0,
  success INTEGER NOT NULL DEFAULT 0,
  failure INTEGER NOT NULL DEFAULT 0,
  validation_failures INTEGER NOT NULL DEFAULT 0,
  denied INTEGER NOT NULL DEFAULT 0,
  sessions INTEGER NOT NULL DEFAULT 0,
  last_used_at TEXT
);
CREATE TABLE IF NOT EXISTS tool_invocation_sessions (
  tool_id TEXT NOT NULL REFERENCES tools(id) ON DELETE CASCADE,
  session_id TEXT NOT NULL,
  invocation_count INTEGER NOT NULL,
  PRIMARY KEY(tool_id, session_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_inv_tool_created ON invocations(tool_id, created_at);

DROP TRIGGER IF EXISTS tool_invocation_summary_insert;
DROP TRIGGER IF EXISTS tool_invocation_summary_update;
DROP TRIGGER IF EXISTS tool_invocation_summary_delete;
DROP TRIGGER IF EXISTS tool_invocation_sessions_insert;
DROP TRIGGER IF EXISTS tool_invocation_sessions_delete;
DELETE FROM tool_invocation_sessions;
DELETE FROM tool_invocation_summary;

INSERT INTO tool_invocation_summary
    (tool_id, total, success, failure, validation_failures, denied, sessions, last_used_at)
SELECT tool_id, COUNT(*), COALESCE(SUM(status='success'), 0),
       COALESCE(SUM(status='failure'), 0), COALESCE(SUM(tag='validation'), 0),
       COALESCE(SUM(status='denied'), 0), COUNT(DISTINCT session_id), MAX(created_at)
FROM invocations GROUP BY tool_id;
INSERT INTO tool_invocation_sessions(tool_id, session_id, invocation_count)
SELECT tool_id, session_id, COUNT(*) FROM invocations
WHERE session_id IS NOT NULL GROUP BY tool_id, session_id;

CREATE TRIGGER tool_invocation_sessions_insert AFTER INSERT ON tool_invocation_sessions
BEGIN
  UPDATE tool_invocation_summary SET sessions=sessions+1 WHERE tool_id=NEW.tool_id;
END;
CREATE TRIGGER tool_invocation_sessions_delete AFTER DELETE ON tool_invocation_sessions
BEGIN
  UPDATE tool_invocation_summary SET sessions=sessions-1 WHERE tool_id=OLD.tool_id;
END;

CREATE TRIGGER tool_invocation_summary_insert AFTER INSERT ON invocations
BEGIN
  INSERT INTO tool_invocation_summary
      (tool_id, total, success, failure, validation_failures, denied, sessions, last_used_at)
  VALUES (NEW.tool_id, 1, NEW.status='success', NEW.status='failure',
          NEW.tag='validation', NEW.status='denied', 0, NEW.created_at)
  ON CONFLICT(tool_id) DO UPDATE SET
      total=total+1,
      success=success+excluded.success,
      failure=failure+excluded.failure,
      validation_failures=validation_failures+excluded.validation_failures,
      denied=denied+excluded.denied,
      last_used_at=CASE WHEN last_used_at IS NULL OR last_used_at<excluded.last_used_at
                        THEN excluded.last_used_at ELSE last_used_at END;
  INSERT INTO tool_invocation_sessions(tool_id, session_id, invocation_count)
  SELECT NEW.tool_id, NEW.session_id, 1 WHERE NEW.session_id IS NOT NULL
  ON CONFLICT(tool_id, session_id) DO UPDATE SET invocation_count=invocation_count+1;
END;

CREATE TRIGGER tool_invocation_summary_update
AFTER UPDATE OF tool_id, session_id, status, tag, created_at ON invocations
WHEN OLD.tool_id IS NOT NEW.tool_id OR OLD.session_id IS NOT NEW.session_id
  OR OLD.status IS NOT NEW.status OR OLD.tag IS NOT NEW.tag
  OR OLD.created_at IS NOT NEW.created_at
BEGIN
  UPDATE tool_invocation_summary
  SET total=total-1,
      success=success-(OLD.status='success'),
      failure=failure-(OLD.status='failure'),
      validation_failures=validation_failures-(OLD.tag='validation'),
      denied=denied-(OLD.status='denied'),
      last_used_at=CASE WHEN last_used_at=OLD.created_at
                        THEN (SELECT MAX(created_at) FROM invocations WHERE tool_id=OLD.tool_id)
                        ELSE last_used_at END
  WHERE tool_id=OLD.tool_id;
  INSERT INTO tool_invocation_summary
      (tool_id, total, success, failure, validation_failures, denied, sessions, last_used_at)
  VALUES (NEW.tool_id, 1, NEW.status='success', NEW.status='failure',
          NEW.tag='validation', NEW.status='denied', 0, NEW.created_at)
  ON CONFLICT(tool_id) DO UPDATE SET
      total=total+1,
      success=success+excluded.success,
      failure=failure+excluded.failure,
      validation_failures=validation_failures+excluded.validation_failures,
      denied=denied+excluded.denied,
      last_used_at=CASE WHEN last_used_at IS NULL OR last_used_at<excluded.last_used_at
                        THEN excluded.last_used_at ELSE last_used_at END;
  UPDATE tool_invocation_sessions
  SET invocation_count=invocation_count-1
  WHERE (OLD.tool_id IS NOT NEW.tool_id OR OLD.session_id IS NOT NEW.session_id)
    AND tool_id=OLD.tool_id AND session_id=OLD.session_id;
  DELETE FROM tool_invocation_sessions
  WHERE tool_id=OLD.tool_id AND session_id=OLD.session_id AND invocation_count<=0;
  INSERT INTO tool_invocation_sessions(tool_id, session_id, invocation_count)
  SELECT NEW.tool_id, NEW.session_id, 1
  WHERE NEW.session_id IS NOT NULL
    AND (OLD.tool_id IS NOT NEW.tool_id OR OLD.session_id IS NOT NEW.session_id)
  ON CONFLICT(tool_id, session_id) DO UPDATE SET invocation_count=invocation_count+1;
END;

CREATE TRIGGER tool_invocation_summary_delete AFTER DELETE ON invocations
BEGIN
  UPDATE tool_invocation_summary
  SET total=total-1,
      success=success-(OLD.status='success'),
      failure=failure-(OLD.status='failure'),
      validation_failures=validation_failures-(OLD.tag='validation'),
      denied=denied-(OLD.status='denied'),
      last_used_at=CASE WHEN last_used_at=OLD.created_at
                        THEN (SELECT MAX(created_at) FROM invocations WHERE tool_id=OLD.tool_id)
                        ELSE last_used_at END
  WHERE tool_id=OLD.tool_id;
  UPDATE tool_invocation_sessions SET invocation_count=invocation_count-1
  WHERE tool_id=OLD.tool_id AND session_id=OLD.session_id;
  DELETE FROM tool_invocation_sessions
  WHERE tool_id=OLD.tool_id AND session_id=OLD.session_id AND invocation_count<=0;
END;
"#;

fn migrate_v80(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE VIRTUAL TABLE messages_unicode_fts USING fts5(
           grams, content='', tokenize='unicode61 remove_diacritics 0'
         );",
    )?;
    let mut statement = conn.prepare("SELECT rowid,content FROM messages ORDER BY rowid")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let content: String = row.get(1)?;
        let grams = unicode_search_tokens(&content);
        if !grams.is_empty() {
            conn.execute(
                "INSERT INTO messages_unicode_fts(rowid,grams) VALUES(?1,?2)",
                params![rowid, grams.join(" ")],
            )?;
        }
    }
    Ok(())
}

fn migrate_v81(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS imported_session_bundles (
           fingerprint TEXT PRIMARY KEY,
           session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS idx_imported_session_bundles_session
           ON imported_session_bundles(session_id);",
    )?;
    Ok(())
}

fn migrate_v82(conn: &Connection) -> Result<()> {
    add_column(conn, "jobs", "source_session_id TEXT")?;
    Ok(())
}

/// Migration steps by the version they produce.
const MIGRATIONS: [(i64, MigrationStep); 88] = [
    (1, |c| Ok(c.execute_batch(SCHEMA_V1)?)),
    (2, |c| {
        add_column(c, "messages", "meta TEXT")?;
        Ok(c.execute_batch(SCHEMA_V2)?)
    }),
    (3, |c| {
        add_column(c, "tools", "cooldown_until TEXT")?;
        add_column(
            c,
            "tools",
            "consecutive_failures INTEGER NOT NULL DEFAULT 0",
        )?;
        add_column(c, "invocations", "retried INTEGER NOT NULL DEFAULT 0")?;
        Ok(c.execute_batch(SCHEMA_V3)?)
    }),
    (4, |c| Ok(c.execute_batch(SCHEMA_V4)?)),
    (5, |c| Ok(c.execute_batch(SCHEMA_V5)?)),
    (6, |c| Ok(c.execute_batch(SCHEMA_V6)?)),
    (7, |c| Ok(c.execute_batch(SCHEMA_V7)?)),
    (8, |c| Ok(c.execute_batch(SCHEMA_V8)?)),
    (9, |c| Ok(c.execute_batch(SCHEMA_V9)?)),
    (10, |c| Ok(c.execute_batch(SCHEMA_V10)?)),
    (11, |c| Ok(c.execute_batch(SCHEMA_V11)?)),
    (12, |c| {
        add_column(c, "session_tools", "pinned_version INTEGER")?;
        add_column(c, "session_tools", "pinned_def TEXT")
    }),
    (13, |c| add_column(c, "sessions", "system_prompt TEXT")),
    (14, |c| {
        add_column(c, "session_tools", "unload INTEGER NOT NULL DEFAULT 0")
    }),
    (15, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS mcp_server_grants (server TEXT PRIMARY KEY, approved_at TEXT NOT NULL);",
        )?)
    }),
    (16, |c| Ok(c.execute_batch(SCHEMA_V16)?)),
    (17, |c| Ok(c.execute_batch(SCHEMA_V17)?)),
    (18, |c| {
        add_column(c, "memories", "proposal_id TEXT")?;
        short_ids::migrate_applied_memories(c, uuid::Uuid::new_v4)
    }),
    // Run-level metrics (SPEC §8.7).
    (19, |c| {
        add_column(c, "runs", "steps INTEGER NOT NULL DEFAULT 0")?;
        add_column(c, "runs", "followup TEXT NOT NULL DEFAULT ''")
    }),
    (20, |c| Ok(c.execute_batch(SCHEMA_V20)?)),
    // Provider tokens attributed to Invocations (SPEC §8.1 metric 3).
    (21, |c| {
        add_column(c, "invocations", "tokens INTEGER NOT NULL DEFAULT 0")
    }),
    (22, |c| Ok(c.execute_batch(SCHEMA_V22)?)),
    (23, |c| Ok(c.execute_batch(SCHEMA_V23)?)),
    (24, |c| Ok(c.execute_batch(SCHEMA_V24)?)),
    (25, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS optimiser_queue (tool_id TEXT PRIMARY KEY, queued_at TEXT NOT NULL);",
        )?)
    }),
    // Why a Run stopped (paused provider error, crash, interrupt).
    (26, |c| {
        add_column(c, "runs", "error TEXT NOT NULL DEFAULT ''")
    }),
    // Session delete with an undo window (SPEC §5.1).
    (27, |c| add_column(c, "sessions", "deleted_at TEXT")),
    (28, |c| Ok(c.execute_batch(SCHEMA_V28)?)),
    // Which role/model a sub-agent ran on (SPEC §4.5).
    (29, |c| {
        add_column(c, "subagents", "model TEXT NOT NULL DEFAULT ''")
    }),
    // Per-task routing stats for roles (SPEC §4.6).
    (30, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS task_stats (
               id TEXT PRIMARY KEY, role TEXT NOT NULL, model TEXT NOT NULL,
               session_id TEXT, run_id TEXT, task_hash TEXT NOT NULL,
               ms INTEGER NOT NULL, tokens INTEGER NOT NULL, turns INTEGER NOT NULL,
               outcome TEXT NOT NULL, created_at TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_task_stats ON task_stats(role, model);",
        )?)
    }),
    // Agent changes to the harness, with what they replaced (SPEC §7.13).
    (31, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS harness_changes (
               id TEXT PRIMARY KEY, op TEXT NOT NULL, target TEXT NOT NULL,
               before TEXT NOT NULL, after TEXT NOT NULL, tool TEXT NOT NULL,
               reason TEXT NOT NULL, undone INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);",
        )?)
    }),
    // A working directory per Session (SPEC §5.1).
    (32, |c| add_column(c, "sessions", "cwd TEXT")),
    // Pinned Sessions (SPEC §10.4).
    (33, |c| {
        add_column(c, "sessions", "pinned INTEGER NOT NULL DEFAULT 0")
    }),
    // Archived Sessions (SPEC §10.4).
    (34, |c| {
        add_column(c, "sessions", "archived INTEGER NOT NULL DEFAULT 0")
    }), // Session tags, a JSON array (SPEC §10.4).
    (35, |c| {
        add_column(c, "sessions", "tags TEXT NOT NULL DEFAULT '[]'")
    }),
    // Per-Session standing instructions (SPEC §5.1).
    (36, |c| add_column(c, "sessions", "instructions TEXT")),
    // Session templates (SPEC §5.1).
    (37, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_templates (
               name TEXT PRIMARY KEY, model TEXT, reasoning_effort TEXT,
               instructions TEXT, cwd TEXT, first_message TEXT, created_at TEXT NOT NULL);",
        )?)
    }),
    // Model outcomes over time, for ranged Metrics (SPEC §10.4).
    (38, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS model_events (
               model TEXT NOT NULL, ok INTEGER NOT NULL, ms INTEGER NOT NULL, created_at TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_model_events ON model_events(created_at);",
        )?)
    }),
    // Storage performance: the indexes the query plans asked for, and the
    // Session summary denormalised onto the Session row (SPEC §9.4).
    (39, migrate_v39),
    // A short human title for each Tool (SPEC §7.2).
    (40, |c| {
        add_column(c, "tools", "title TEXT NOT NULL DEFAULT ''")
    }),
    // Topic tags on each Tool, a JSON array (SPEC §7.2).
    (41, |c| {
        add_column(c, "tools", "tags TEXT NOT NULL DEFAULT '[]'")
    }),
    // Tools the user pinned for the agent (SPEC §7.1).
    (42, |c| {
        add_column(c, "tools", "user_pinned INTEGER NOT NULL DEFAULT 0")
    }),
    // Tools the user switched off without retiring them (SPEC §7.2).
    (43, |c| {
        add_column(c, "tools", "disabled INTEGER NOT NULL DEFAULT 0")
    }),
    // A Tool's own model use per Invocation: tokens, priced USD, and
    // whether any of it had no price (SPEC §10.4).
    (44, |c| {
        add_column(c, "invocations", "model_tokens INTEGER NOT NULL DEFAULT 0")?;
        add_column(c, "invocations", "model_cost REAL NOT NULL DEFAULT 0")?;
        add_column(
            c,
            "invocations",
            "model_unpriced INTEGER NOT NULL DEFAULT 0",
        )
    }),
    // Which client answered each stored approval (SPEC §10.3).
    (45, |c| {
        add_column(c, "approvals", "granted_by TEXT NOT NULL DEFAULT ''")
    }),
    // Provider-reported cost and cache writes per request (SPEC §10.6).
    (46, |c| {
        add_column(c, "run_usage", "cost REAL")?;
        add_column(
            c,
            "run_usage",
            "cache_write_tokens INTEGER NOT NULL DEFAULT 0",
        )
    }),
    // Capabilities the user always denies (SPEC §10.3).
    (47, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS denials (
               capability TEXT PRIMARY KEY, tool_name TEXT NOT NULL,
               denied_by TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);",
        )?)
    }),
    // Jobs: overlap policy, delivery targets and a run history (SPEC §9.7).
    (48, |c| {
        add_column(c, "jobs", "overlap TEXT NOT NULL DEFAULT 'skip'")?;
        add_column(c, "jobs", "deliver TEXT")?;
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS job_runs (
               id TEXT PRIMARY KEY, job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
               session_id TEXT, trigger TEXT NOT NULL, status TEXT NOT NULL,
               detail TEXT NOT NULL DEFAULT '', cost REAL,
               started_at TEXT NOT NULL, finished_at TEXT);
             CREATE INDEX IF NOT EXISTS idx_job_runs ON job_runs(job_id, started_at);",
        )?)
    }),
    // Why a skill was retired; which memories a Run's prompt carried
    // (SPEC §7.10, §7.11).
    (49, |c| {
        add_column(c, "skills", "retire_reason TEXT")?;
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS run_memories (
               run_id TEXT NOT NULL, memory_id TEXT NOT NULL,
               PRIMARY KEY (run_id, memory_id));",
        )?)
    }),
    // The user's own verdict on a Run's answer (👍/👎, SPEC §8.7).
    (50, |c| {
        add_column(c, "runs", "rating TEXT NOT NULL DEFAULT ''")?;
        add_column(c, "runs", "rating_comment TEXT")
    }),
    // Files a Run's Tools changed, with what they held before (SPEC §5.7).
    (51, |c| {
        add_column(c, "sessions", "plan TEXT")?;
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS run_files (
               run_id TEXT NOT NULL, session_id TEXT NOT NULL, path TEXT NOT NULL,
               existed INTEGER NOT NULL, kept INTEGER NOT NULL, before BLOB,
               created_at TEXT NOT NULL,
               PRIMARY KEY (run_id, path));
             CREATE INDEX IF NOT EXISTS idx_run_files_session ON run_files(session_id, created_at);",
        )?)
    }),
    // Nested model spend (llm.complete, sub-agents) is tagged so it counts
    // toward usage and budgets but not the context estimate.
    (52, |c| {
        add_column(c, "run_usage", "source TEXT NOT NULL DEFAULT 'run'")
    }),
    // Attachments waiting for a Session's next message survive a restart (#857).
    (53, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS pending_attachments (
               session_id TEXT NOT NULL, att TEXT NOT NULL, created_at TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_pending_att_session ON pending_attachments(session_id);",
        )?)
    }),
    // Which provider served each request, for its own prices (#810); ''
    // for rows from before (priced as the default provider's).
    // Which provider served each request, for its own prices (#810; '' for
    // older rows, priced as the default's). The table loses its Session
    // foreign key: the daemon's own calls (compaction, the optimiser…)
    // often have no Session but still count (#806).
    (54, |c| {
        add_column(c, "run_usage", "provider TEXT NOT NULL DEFAULT ''")?;
        Ok(c.execute_batch(
            "CREATE TABLE run_usage_new (
               session_id TEXT NOT NULL, run_id TEXT NOT NULL, model TEXT NOT NULL,
               prompt_tokens INTEGER NOT NULL, completion_tokens INTEGER NOT NULL,
               reasoning_tokens INTEGER NOT NULL, cached_tokens INTEGER NOT NULL,
               created_at TEXT NOT NULL, cache_write_tokens INTEGER NOT NULL DEFAULT 0,
               cost REAL, source TEXT NOT NULL DEFAULT 'run', provider TEXT NOT NULL DEFAULT '');
             INSERT INTO run_usage_new(session_id, run_id, model, prompt_tokens, completion_tokens,
               reasoning_tokens, cached_tokens, created_at, cache_write_tokens, cost, source, provider)
               SELECT session_id, run_id, model, prompt_tokens, completion_tokens,
               reasoning_tokens, cached_tokens, created_at, cache_write_tokens, cost, source, provider
               FROM run_usage;
             DROP TABLE run_usage;
             ALTER TABLE run_usage_new RENAME TO run_usage;
             CREATE INDEX IF NOT EXISTS idx_run_usage_session ON run_usage(session_id, created_at);
             CREATE INDEX IF NOT EXISTS idx_run_usage_run ON run_usage(run_id);",
        )?)
    }),
    // A grant names the code it was given for (#704); older grants get
    // theirs the first time they are used.
    (55, |c| add_column(c, "approvals", "code_hash TEXT")),
    // Where an automatic name came from (#871): 'heuristic' names are
    // provisional and the naming model replaces them; NULL is the default
    // name, a user's name, or an earlier version's.
    (56, |c| add_column(c, "sessions", "name_source TEXT")),
    // MCP chain suggestions the agent or user dismissed (#771).
    (57, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS dismissed_mcp_chains (
               first TEXT NOT NULL, second TEXT NOT NULL, dismissed_at TEXT NOT NULL,
               PRIMARY KEY (first, second));",
        )?)
    }),
    (58, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE token_calibration (
                provider_key TEXT NOT NULL, model TEXT NOT NULL,
                ratio REAL NOT NULL, samples INTEGER NOT NULL,
                PRIMARY KEY(provider_key, model));",
        )?)
    }),
    (59, |c| {
        c.execute_batch("CREATE TABLE run_forecasts (run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE, forecast TEXT NOT NULL); CREATE TRIGGER immutable_run_forecast BEFORE UPDATE ON run_forecasts BEGIN SELECT RAISE(ABORT, 'Run forecast is immutable'); END; CREATE TABLE forecast_request_counts(run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE, source TEXT NOT NULL, expected INTEGER NOT NULL, PRIMARY KEY(run_id,source));")?;
        add_column(c, "run_usage", "usage_complete INTEGER NOT NULL DEFAULT 0")
    }),
    (60, |c| {
        // Deliberately no parent foreign key: deleting a parent must preserve
        // both children and their historical parent identity.
        add_column(c, "sessions", "forked_from TEXT")?;
        add_column(c, "sessions", "fork_point_seq INTEGER CHECK((forked_from IS NULL AND fork_point_seq IS NULL) OR (forked_from IS NOT NULL AND fork_point_seq IS NOT NULL AND fork_point_seq>=0))")?;
        c.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_sessions_forked_from ON sessions(forked_from);",
        )?;
        Ok(())
    }),
    (61, |c| {
        // No backfill from timestamps or message sequence guesses. Deleted
        // messages must not cascade-delete the billing history of old Runs.
        add_column(c, "runs", "start_message_id TEXT")?;
        add_column(
            c,
            "runs",
            "start_message_seq INTEGER CHECK(start_message_seq IS NULL OR start_message_seq>=0)",
        )?;
        add_column(c, "runs", "end_message_id TEXT")?;
        add_column(
            c,
            "runs",
            "end_message_seq INTEGER CHECK(end_message_seq IS NULL OR end_message_seq>=0)",
        )
    }),
    (62, |c| {
        add_column(
            c,
            "run_usage",
            "cost_unknown INTEGER NOT NULL DEFAULT 0 CHECK(cost_unknown IN (0,1))",
        )
    }),
    (63, |c| add_column(c, "run_files", "before_metadata TEXT")),
    (64, |c| Ok(c.execute_batch(routing_storage::SCHEMA)?)),
    (65, |c| Ok(c.execute_batch(replay_storage::SCHEMA)?)),
    (66, |c| {
        add_column(c, "run_files", "before_kind TEXT")?;
        add_column(c, "run_files", "after_state TEXT")?;
        add_column(c, "run_files", "not_kept_reason TEXT")?;
        add_column(c, "runs", "untracked_writes_possible INTEGER NOT NULL DEFAULT 0 CHECK(untracked_writes_possible IN (0,1))")
    }),
    (67, |c| {
        add_column(c, "sessions", "plan_state TEXT")?;
        Ok(c.execute_batch(run_state_storage::SCHEMA)?)
    }),
    // Versions 68 and 69 were unpublished preview schemas.
    (70, |c| {
        add_column(c, "queued_messages", "position INTEGER")?;
        add_column(c, "queued_messages", "revision INTEGER NOT NULL DEFAULT 0")?;
        Ok(c.execute_batch("CREATE INDEX IF NOT EXISTS idx_queued_order ON queued_messages(session_id,COALESCE(position,id),id)")?)
    }),
    (71, migrate_v71),
    (72, topic_schema_v72::migrate),
    (73, |c| {
        add_column(c,"topics","allow_external_context INTEGER NOT NULL DEFAULT 0 CHECK(allow_external_context IN (0,1))")
    }),
    (74, |c| add_column(c, "messages", "generated_by TEXT")),
    (75, |c| {
        add_column(c, "topics", "permission_rules TEXT NOT NULL DEFAULT '[]'")
    }),
    (76, |c| {
        add_column(
            c,
            "topics",
            r#"limits TEXT NOT NULL DEFAULT '{"max_retries_per_step":3,"max_attempts_per_topic":20}'"#,
        )
    }),
    (77, |c| {
        Ok(c.execute_batch(
            "CREATE TABLE IF NOT EXISTS durable_send_receipts (
               session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
               client_msg_id TEXT NOT NULL,
               outcome TEXT NOT NULL,
               PRIMARY KEY(session_id, client_msg_id)
             );",
        )?)
    }),
    (78, |c| {
        add_column(
            c,
            "queued_messages",
            "no_pending_attachments INTEGER NOT NULL DEFAULT 0 CHECK(no_pending_attachments IN (0,1))",
        )
    }),
    (79, |c| Ok(c.execute_batch(SCHEMA_V79)?)),
    (80, migrate_v80),
    (81, migrate_v81),
    (82, migrate_v82),
    (83, |c| {
        add_column(c, "invocations", "served_models TEXT NOT NULL DEFAULT '[]'")
    }),
    (84, |c| add_column(c, "subagents", "served_model TEXT")),
    (85, |c| Ok(c.execute_batch(SCHEMA_V85_TOOL_STORE_USAGE)?)),
    (86, |c| {
        add_column(c, "jobs", "schedule_text TEXT")?;
        c.execute(
            "UPDATE jobs SET schedule_text=cron WHERE schedule_text IS NULL AND cron IS NOT NULL",
            [],
        )?;
        Ok(())
    }),
    (87, |c| {
        add_column(
            c,
            "runs",
            "run_usd_parent_id TEXT REFERENCES runs(id) ON DELETE SET NULL",
        )
    }),
    (88, |c| Ok(c.execute_batch(SCHEMA_V88_RUN_MEMORIES)?)),
    (89, |c| {
        add_column(
            c,
            "sessions",
            "transcript_mutation_revision INTEGER NOT NULL DEFAULT 0",
        )?;
        c.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS messages_transcript_revision_update
               AFTER UPDATE ON messages
               BEGIN
                 UPDATE sessions SET transcript_mutation_revision = transcript_mutation_revision + 1
                  WHERE id = OLD.session_id;
                 UPDATE sessions SET transcript_mutation_revision = transcript_mutation_revision + 1
                  WHERE id = NEW.session_id AND NEW.session_id != OLD.session_id;
               END;
             CREATE TRIGGER IF NOT EXISTS messages_transcript_revision_delete
               AFTER DELETE ON messages
               BEGIN
                 UPDATE sessions SET transcript_mutation_revision = transcript_mutation_revision + 1
                  WHERE id = OLD.session_id;
               END;",
        )?;
        Ok(())
    }),
    (90, routing_audit::migrate_v90),
];

/// Empty schema at a stamped historical version, for offline backup inspection.
/// Applies the same ordered migration prefix without opening/upgrading a backup.
pub(crate) fn schema_at(version: i64) -> Result<Connection> {
    if !(1..=SCHEMA_VERSION).contains(&version) || unsupported_preview_schema(version) {
        return Err(anyhow!("unsupported backup schema v{version}"));
    }
    let conn = Connection::open_in_memory()?;
    register_text_functions(&conn)?;
    for (target, step) in MIGRATIONS {
        if target <= version {
            step(&conn)?;
        }
    }
    Ok(conn)
}

fn register_text_functions(conn: &Connection) -> Result<()> {
    // SQLite's built-in lower() is ASCII-only. Mirror the catalog query's
    // Rust lowercase mapping, without changing collation or indexed sort.
    conn.create_scalar_function(
        "formless_catalog_lower",
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| Ok(ctx.get::<String>(0)?.to_lowercase()),
    )?;
    // SQLite's octet_length counts bytes in the database encoding. Rusqlite
    // exposes TEXT as UTF-8, so this uses the same units as Rust's str::len
    // even for restored UTF-16 profiles, including embedded NULs.
    conn.create_scalar_function(
        "formless_utf8_bytes",
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| match ctx.get_raw(0) {
            ValueRef::Null => Ok(None),
            ValueRef::Text(bytes) | ValueRef::Blob(bytes) => Ok(Some(bytes.len() as i64)),
            value => Err(rusqlite::Error::InvalidFunctionParameterType(
                0,
                value.data_type(),
            )),
        },
    )?;
    Ok(())
}

/// Bring the schema to [`SCHEMA_VERSION`] (SPEC §9.4). An existing
/// database is backed up first; each step runs in its own transaction
/// together with its version bump, so a failure leaves the database at
/// the last completed version.
fn migrate(
    conn: &Connection,
    file: Option<&Path>,
    record_phase: &mut impl FnMut(&'static str, std::time::Instant),
) -> Result<()> {
    register_text_functions(conn)?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if unsupported_preview_schema(version) {
        return Err(anyhow!("database schema v{version} is an unsupported preview schema (this build writes v{SCHEMA_VERSION})"));
    }
    if version > SCHEMA_VERSION {
        return Err(anyhow!(
            "database schema v{version} is newer than this build (v{SCHEMA_VERSION}); upgrade formless"
        ));
    }
    let backup_started = std::time::Instant::now();
    let backup = if version > 0 && version < SCHEMA_VERSION {
        file.map(|f| backup_before_migration(conn, f, version))
            .transpose()?
    } else {
        None
    };
    if backup.is_some() {
        record_phase("migration_backup", backup_started);
    }
    let started = std::time::Instant::now();
    let result: Result<()> = (|| {
        for (target, step) in MIGRATIONS {
            if version < target {
                let tx = conn.unchecked_transaction()?;
                step(&tx).with_context(|| format!("migrate database to v{target}"))?;
                tx.execute_batch(&format!("PRAGMA user_version={target};"))?;
                tx.commit()?;
            }
        }
        Ok(())
    })();
    if let (Some(file), Some(backup)) = (file, backup.as_ref()) {
        if result.is_err() {
            // Earlier steps may have committed. Remember this exact failed
            // state so the next attempt reuses the original recovery point.
            if let Err(error) = remember_migration_backup(conn, file, backup) {
                tracing::warn!(%error, "could not remember migration backup; it remains preserved");
            }
        } else {
            let _ = std::fs::remove_file(migration_receipt_path(file));
        }
    }
    if version < SCHEMA_VERSION {
        record_phase("migration_steps", started);
    }
    result?;
    conn.execute_batch(DERIVED_INDEXES)
        .context("create derived database indexes")
}

/// Whether `e` says the database file itself is damaged (corrupt, or not a
/// database at all), and how.
fn corrupt_detail(e: &anyhow::Error) -> Option<String> {
    e.chain()
        .find_map(|c| match c.downcast_ref::<rusqlite::Error>()? {
            rusqlite::Error::SqliteFailure(f, msg)
                if matches!(
                    f.code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                ) =>
            {
                Some(msg.clone().unwrap_or_else(|| f.to_string()))
            }
            _ => None,
        })
}

/// The newest backup of `file`: a pre-migration copy beside it or a daily
/// one in `backups/`.
pub fn newest_backup(file: &Path) -> Option<PathBuf> {
    let dir = file.parent()?;
    let name = file.file_name()?.to_string_lossy().into_owned();
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for d in [dir.to_path_buf(), dir.join("backups")] {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let ours = (n.starts_with(&name) && n.ends_with(".bak"))
                || (n.starts_with("formless-") && n.ends_with(".db"));
            if let (true, Ok(m)) = (ours, e.metadata().and_then(|m| m.modified())) {
                found.push((m, e.path()));
            }
        }
    }
    found.sort();
    found.pop().map(|(_, p)| p)
}

/// The error for a damaged database: what is wrong, that nothing was
/// replaced, and which backup to restore (§16).
fn damaged(file: &Path, detail: &str) -> anyhow::Error {
    let next = match newest_backup(file) {
        Some(b) => format!(
            "Stop the daemon and restore the newest backup: formless restore {}",
            b.display()
        ),
        None => {
            "No backup was found next to it; keep the file for recovery (sqlite3 .recover).".into()
        }
    };
    anyhow!(
        "the database {} is damaged ({detail}). Formless stopped and left it untouched. {next}",
        file.display()
    )
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MigrationBackupReceipt {
    state_sha256: String,
    backup_name: String,
    backup_sha256: String,
}

fn migration_receipt_path(file: &Path) -> PathBuf {
    file.with_extension("migration-backup.json")
}

fn file_sha256(file: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut input = std::fs::File::open(file)?;
    let mut hash = Sha256::new();
    // Allocate directly on the heap; Box::new([0; N]) can still construct a
    // large temporary on the Windows main-thread stack in debug builds.
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// A checkpoint makes the source fingerprint independent of WAL teardown
/// when this connection closes. Busy readers disable reuse rather than
/// allowing a receipt to describe only part of the database.
fn migration_state_sha256(conn: &Connection, file: &Path) -> Result<Option<String>> {
    let before: i64 = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Ok(None);
    }
    let hash = file_sha256(file)?;
    let after: i64 = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;
    // Another connection committing during the checkpoint/hash must not
    // make a receipt bless a fingerprint of only the main file.
    let wal = PathBuf::from(format!("{}-wal", file.display()));
    if before != after || std::fs::metadata(wal).is_ok_and(|m| m.len() != 0) {
        return Ok(None);
    }
    Ok(Some(hash))
}

fn remember_migration_backup(conn: &Connection, file: &Path, backup: &Path) -> Result<()> {
    let Some(state_sha256) = migration_state_sha256(conn, file)? else {
        return Ok(());
    };
    let receipt = MigrationBackupReceipt {
        state_sha256,
        backup_name: backup
            .file_name()
            .context("backup has no filename")?
            .to_str()
            .context("backup filename is not UTF-8")?
            .to_string(),
        backup_sha256: file_sha256(backup)?,
    };
    let destination = migration_receipt_path(file);
    let temporary = destination.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    use std::io::Write;
    let written = (|| -> Result<()> {
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        output.write_all(&serde_json::to_vec(&receipt)?)?;
        output.sync_all()?;
        std::fs::rename(&temporary, &destination)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

fn reusable_migration_backup(conn: &Connection, file: &Path) -> Option<PathBuf> {
    let receipt: MigrationBackupReceipt =
        serde_json::from_slice(&std::fs::read(migration_receipt_path(file)).ok()?).ok()?;
    let name = file.file_name()?.to_str()?;
    // A receipt can only name one of this database's adjacent snapshots.
    let filename = Path::new(&receipt.backup_name);
    if filename.file_name()?.to_str()? != receipt.backup_name
        || !receipt.backup_name.starts_with(&format!("{name}.v"))
        || !receipt.backup_name.ends_with(".bak")
    {
        return None;
    }
    let backup = file.with_file_name(&receipt.backup_name);
    if !std::fs::symlink_metadata(&backup)
        .ok()?
        .file_type()
        .is_file()
        || migration_state_sha256(conn, file).ok()?? != receipt.state_sha256
        || file_sha256(&backup).ok()? != receipt.backup_sha256
    {
        return None;
    }
    Some(backup)
}

#[test]
fn interrupted_handle_notes_commit_once_per_session_and_survive_failed_recovery() {
    let store = Store::open_in_memory().unwrap();
    let mut sessions = [
        store.create_session(None).unwrap(),
        store.create_session(None).unwrap(),
    ];
    sessions.sort_by(|a, b| a.id.cmp(&b.id));
    let [prior, session] = sessions;
    store
        .add_pending_handle("h0", &prior.id, "background-tool")
        .unwrap();
    for handle in ["h1", "h2"] {
        store
            .add_pending_handle(handle, &session.id, "background-tool")
            .unwrap();
    }
    store
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER fail_second_restart_note BEFORE INSERT ON messages
         WHEN NEW.content LIKE 'Invocation h2 %' BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
        )
        .unwrap();
    assert!(store.recover_pending_handle_notes().is_err());
    assert_eq!(store.list_messages(&prior.id).unwrap().len(), 1);
    assert_eq!(
        store.pending_handle("h0").unwrap().unwrap().1,
        "interrupted"
    );
    assert!(store.list_messages(&session.id).unwrap().is_empty());
    for handle in ["h1", "h2"] {
        assert_eq!(store.pending_handle(handle).unwrap().unwrap().1, "pending");
    }
    store
        .conn
        .execute_batch("DROP TRIGGER fail_second_restart_note")
        .unwrap();
    store.recover_pending_handle_notes().unwrap();
    store.recover_pending_handle_notes().unwrap();
    assert_eq!(store.list_messages(&prior.id).unwrap().len(), 1);
    assert_eq!(store.list_messages(&session.id).unwrap().len(), 2);
    for handle in ["h1", "h2"] {
        assert_eq!(
            store.pending_handle(handle).unwrap().unwrap().1,
            "interrupted"
        );
    }
}

/// Estimate the room needed for one compact copy. The current SQLite page
/// image includes WAL changes and freelist pages need no space in the copy.
fn migration_backup_bytes(conn: &Connection) -> Result<u64> {
    let page_count: u64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let free_pages: u64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    let page_size: u64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    Ok(page_count
        .saturating_sub(free_pages)
        .saturating_mul(page_size))
}

fn require_migration_backup_space(path: &Path, needed: u64, available: u64) -> Result<()> {
    anyhow::ensure!(
        available >= needed,
        "insufficient space for a pre-migration backup next to {}: approximately {needed} bytes required, {available} bytes available; free space and retry",
        path.display()
    );
    Ok(())
}

/// Consistent copy (WAL included) next to the database, named after the
/// version it holds and the time it was taken.
fn backup_before_migration(conn: &Connection, file: &Path, version: i64) -> Result<PathBuf> {
    backup_before_migration_with_probe(conn, file, version, crate::housekeeping::available_space)
}

fn backup_before_migration_with_probe(
    conn: &Connection,
    file: &Path,
    version: i64,
    available_space: impl FnOnce(&Path) -> std::io::Result<u64>,
) -> Result<PathBuf> {
    if let Some(backup) = reusable_migration_backup(conn, file) {
        return Ok(backup);
    }
    let stamp = format!(
        "{}-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ"),
        uuid::Uuid::new_v4()
    );
    let name = format!(
        "{}.v{version}-{stamp}.bak",
        file.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("formless.db")
    );
    let dest = file.with_file_name(name);
    let needed = migration_backup_bytes(conn)?;
    // Check the snapshot's volume, not the target of a database symlink.
    let available = std::path::absolute(&dest)
        .and_then(|path| available_space(&path))
        .with_context(|| format!(
            "cannot check free space for the required pre-migration backup at {}; check access and retry",
            dest.display()
        ))?;
    require_migration_backup_space(file, needed, available)?;
    tracing::info!(
        version,
        estimated_bytes = needed,
        "starting pre-migration database backup"
    );
    let started = std::time::Instant::now();
    conn.execute("VACUUM INTO ?1", params![dest.to_string_lossy()])
        .with_context(|| format!("back up database to {}", dest.display()))?;
    tracing::info!(
        version,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "finished pre-migration database backup"
    );
    // Record the initial state too, so an interrupted attempt before its
    // first committed step can reuse the snapshot on restart.
    if let Err(error) = remember_migration_backup(conn, file, &dest) {
        tracing::warn!(%error, "could not remember migration backup; it remains preserved");
    }
    Ok(dest)
}

/// Settings every connection gets. `synchronous=NORMAL` is SQLite's
/// recommendation under WAL: a commit survives an application crash (only a
/// power cut can lose the last few) and, unlike the `FULL` default, needs no
/// fsync — 0.10 ms per commit becomes 0.03 ms, and the daemon commits
/// several times per agent step. The rest are latency settings: a busy
/// timeout instead of an instant `SQLITE_BUSY` when another process (the
/// CLI, another connection of this daemon) holds the write lock, memory for temp
/// B-trees, a 32 MiB page cache, a 256 MiB read map, and a 64 MiB cap so a
/// long Run cannot leave an unbounded `-wal` file behind.
const PRAGMAS: &str = "\
PRAGMA journal_mode=WAL;\
PRAGMA synchronous=NORMAL;\
PRAGMA foreign_keys=ON;\
PRAGMA busy_timeout=5000;\
PRAGMA temp_store=MEMORY;\
PRAGMA cache_size=-32000;\
PRAGMA mmap_size=268435456;\
PRAGMA journal_size_limit=67108864;";

/// A read-only connection: the same memory and locking settings, minus the
/// ones that need write access.
const READER_PRAGMAS: &str = "\
PRAGMA query_only=ON;\
PRAGMA foreign_keys=ON;\
PRAGMA busy_timeout=5000;\
PRAGMA temp_store=MEMORY;\
PRAGMA cache_size=-32000;\
PRAGMA mmap_size=268435456;";

/// In-memory databases (tests) get the settings that do not involve a file.
const MEMORY_PRAGMAS: &str = "\
PRAGMA foreign_keys=ON;\
PRAGMA temp_store=MEMORY;\
PRAGMA cache_size=-32000;";

struct ScopedBusyTimeout<'a> {
    connection: &'a Connection,
    previous: std::time::Duration,
    restore_on_drop: bool,
}

impl<'a> ScopedBusyTimeout<'a> {
    fn nonblocking(connection: &'a Connection) -> Result<Self> {
        let timeout_ms =
            connection.query_row("PRAGMA busy_timeout", [], |row| row.get::<_, i64>(0))?;
        let timeout = Self {
            connection,
            previous: std::time::Duration::from_millis(timeout_ms.max(0) as u64),
            restore_on_drop: true,
        };
        connection.busy_timeout(std::time::Duration::ZERO)?;
        Ok(timeout)
    }

    fn restore(&mut self) -> Result<()> {
        if self.restore_on_drop {
            self.connection.busy_timeout(self.previous)?;
            self.restore_on_drop = false;
        }
        Ok(())
    }
}

impl Drop for ScopedBusyTimeout<'_> {
    fn drop(&mut self) {
        if self.restore_on_drop {
            if let Err(error) = self.connection.busy_timeout(self.previous) {
                tracing::warn!("restore SQLite busy timeout after maintenance: {error}");
            }
        }
    }
}

pub(crate) fn is_sqlite_busy_or_locked(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(error, _)
            if matches!(
                error.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

/// Keep the newest `retention` finished Invocations of a Tool. The old
/// `rowid NOT IN (… ORDER BY rowid DESC LIMIT n)` form made SQLite read the
/// Tool's whole index range on every call; finding the cutoff rowid once
/// and deleting the prefix below it touches the rows that go away only.
/// `running` rows are never pruned: the daemon needs them to mark a crashed
/// invocation interrupted.
fn prune_invocations(tx: &Connection, tool_id: &str, retention: usize) -> Result<()> {
    if retention == 0 {
        tx.execute(
            "DELETE FROM invocations WHERE tool_id=?1 AND status!='running'",
            params![tool_id],
        )?;
        return Ok(());
    }
    let cutoff: i64 = tx.query_row(
        "SELECT COALESCE(MIN(rowid),0) FROM (SELECT rowid FROM invocations \
         WHERE tool_id=?1 AND status!='running' ORDER BY rowid DESC LIMIT ?2)",
        params![tool_id, retention as i64],
        |r| r.get(0),
    )?;
    if cutoff > 0 {
        tx.execute(
            "DELETE FROM invocations WHERE tool_id=?1 AND status!='running' AND rowid < ?2",
            params![tool_id, cutoff],
        )?;
    }
    Ok(())
}

/// Prepared statements kept per connection: the agent loop and the TUI's
/// polling re-run the same few dozen statements, so re-parsing them on
/// every call is pure overhead.
const STMT_CACHE: usize = 128;

impl Drop for Store {
    /// `PRAGMA optimize` is SQLite's documented close-time hook: it runs
    /// ANALYZE only on tables whose query patterns changed since the last
    /// run, so the planner keeps good statistics without a full ANALYZE.
    fn drop(&mut self) {
        let _ = self.conn.execute_batch("PRAGMA optimize;");
    }
}

impl Store {
    pub fn open(file: &Path) -> Result<Self> {
        Self::open_with_startup_phases(file, |_, _| {})
    }

    pub(crate) fn open_with_startup_phases(
        file: &Path,
        mut record_phase: impl FnMut(&'static str, std::time::Instant),
    ) -> Result<Self> {
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| normalize_storage_error(error.into()))?;
        }
        // An existing file that isn't a SQLite database is reported, never
        // replaced by a fresh one (SPEC §16).
        if std::fs::metadata(file).is_ok_and(|m| m.len() > 0) {
            let mut head = [0u8; 16];
            let read = std::fs::File::open(file)
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head));
            if read.is_err() || &head != b"SQLite format 3\0" {
                return Err(damaged(file, "its header is not a SQLite database's"));
            }
        }
        let opened = (|| -> Result<Connection> {
            let conn =
                Connection::open(file).with_context(|| format!("open db {}", file.display()))?;
            conn.execute_batch(PRAGMAS)
                .map_err(|error| normalize_database_error(&conn, error.into()))?;
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })?;
            conn.set_prepared_statement_cache_capacity(STMT_CACHE);
            migrate(&conn, Some(file), &mut record_phase)
                .map_err(|error| normalize_database_error(&conn, error))?;
            Ok(conn)
        })();
        let conn = opened
            .map_err(|e| match corrupt_detail(&e) {
                Some(detail) => damaged(file, &detail),
                None => e,
            })
            .map_err(normalize_storage_error)?;
        Ok(Self {
            conn,
            rewrites: Default::default(),
            registry_revision: Default::default(),
            _forecast_snapshot: None,
            artifact_root: file.parent().map(|parent| parent.join("artifacts")),
            description_notifications: Default::default(),
        })
    }

    /// `PRAGMA quick_check`: every page and index readable. Run once when
    /// the daemon starts (§16); a failure is reported like an unreadable
    /// file.
    pub fn check_integrity(&self, file: &Path) -> Result<()> {
        let mut stmt = self.conn.prepare("PRAGMA quick_check")?;
        let found: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .map_err(|e| damaged(file, &e.to_string()))?
            .collect::<rusqlite::Result<_>>()
            .map_err(|e| damaged(file, &e.to_string()))?;
        if found.len() == 1 && found[0] == "ok" {
            return Ok(());
        }
        let detail: Vec<&str> = found.iter().take(3).map(String::as_str).collect();
        Err(damaged(file, &detail.join("; ")))
    }

    pub(crate) fn probe_write(&self) -> Result<()> {
        if let Some(artifact_root) = self.artifact_root.as_deref() {
            let path = artifact_root.join(format!(".storage-probe-{}", uuid::Uuid::new_v4()));
            let write_result = (|| -> std::io::Result<()> {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?;
                file.write_all(&[0u8; 4096])?;
                file.sync_all()
            })();
            let remove_result = std::fs::remove_file(&path);
            write_result.with_context(|| {
                format!("probe artifact storage at {}", artifact_root.display())
            })?;
            remove_result.with_context(|| {
                format!(
                    "remove artifact storage probe at {}",
                    artifact_root.display()
                )
            })?;
        }
        self.transaction(|store| {
            store.ex(
                "INSERT INTO profile_metadata(key,value)
                 VALUES('storage_probe', printf('%04096d', 1))
                 ON CONFLICT(key) DO UPDATE
                 SET value=printf('%04096d', CAST(value AS INTEGER) + 1)",
                [],
            )?;
            Ok(())
        })
    }

    #[cfg(test)]
    pub(crate) fn limit_to_current_page_count_for_test(&self) -> Result<i64> {
        self.conn.execute_batch("VACUUM")?;
        let page_count: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))?;
        self.conn
            .pragma_update(None, "max_page_count", page_count)
            .map_err(|error| normalize_storage_error(error.into()))?;
        Ok(page_count)
    }

    #[cfg(test)]
    pub(crate) fn set_max_page_count_for_test(&self, page_count: i64) -> Result<()> {
        self.conn
            .pragma_update(None, "max_page_count", page_count)
            .map_err(|error| normalize_storage_error(error.into()))?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_run_status_update_with_full_pages_for_test(
        &self,
        run_id: &str,
    ) -> Result<i64> {
        let run_id = run_id.replace('\'', "''");
        self.conn.execute_batch(&format!(
            "CREATE TABLE storage_full_test_writes(payload BLOB);
             CREATE TRIGGER storage_full_test_run_status
             BEFORE UPDATE OF status ON runs WHEN NEW.id='{run_id}'
             BEGIN
                 INSERT INTO storage_full_test_writes(payload) VALUES(zeroblob(1048576));
             END;"
        ))?;
        self.limit_to_current_page_count_for_test()
    }

    #[cfg(test)]
    pub(crate) fn restore_run_status_update_after_full_pages_for_test(
        &self,
        page_count: i64,
    ) -> Result<()> {
        self.conn.execute_batch(
            "DROP TRIGGER storage_full_test_run_status;
             DROP TABLE storage_full_test_writes;",
        )?;
        self.set_max_page_count_for_test(page_count + 32)
    }

    /// Private snapshot reader; no SQLite connection ever opens the source.
    /// Busy/unsupported native locking fails closed instead of changing WAL/SHM.
    pub fn open_forecast_reader(file: &Path) -> Result<Self> {
        let absolute = std::path::absolute(file)?;
        let directory = absolute
            .parent()
            .context("forecast database has no parent")?
            .to_path_buf();
        let paths = crate::Paths {
            data_dir: directory.clone(),
            config_dir: directory,
            profile: "forecast-snapshot".into(),
        };
        // This compatibility wrapper protects the data tree. Callers with real
        // profile Paths can additionally freeze its separate configuration tree.
        forecast_snapshot::open_file(&paths, &absolute)?.context("forecast database does not exist")
    }

    /// None means genuinely absent: no profile/lock/directory is created.
    pub fn open_forecast_snapshot(paths: &crate::Paths) -> Result<Option<Self>> {
        forecast_snapshot::open(paths)
    }

    /// An extra connection for reads only (the database must already be
    /// migrated). WAL lets it read while the main connection writes.
    pub fn open_reader(file: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open db {}", file.display()))?;
        conn.execute_batch(READER_PRAGMAS)?;
        register_text_functions(&conn)?;
        conn.set_prepared_statement_cache_capacity(STMT_CACHE);
        Ok(Self {
            conn,
            rewrites: Default::default(),
            registry_revision: Default::default(),
            _forecast_snapshot: None,
            artifact_root: file.parent().map(|parent| parent.join("artifacts")),
            description_notifications: Default::default(),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(MEMORY_PRAGMAS)?;
        conn.set_prepared_statement_cache_capacity(STMT_CACHE);
        migrate(&conn, None, &mut |_, _| {})?;
        Ok(Self {
            conn,
            rewrites: Default::default(),
            registry_revision: Default::default(),
            _forecast_snapshot: None,
            artifact_root: None,
            description_notifications: Default::default(),
        })
    }

    pub(crate) fn normalize_write_error(&self, error: anyhow::Error) -> anyhow::Error {
        normalize_database_error(&self.conn, error)
    }

    /// `execute` through the connection's statement cache.
    fn ex(&self, sql: &str, params: impl rusqlite::Params) -> Result<usize> {
        let mut statement = self
            .conn
            .prepare_cached(sql)
            .map_err(|error| self.normalize_write_error(error.into()))?;
        statement
            .execute(params)
            .map_err(|error| self.normalize_write_error(error.into()))
    }

    /// Registry definitions and metadata use this path, not session loads or
    /// usage counters. An enclosing rollback can cause a harmless cache miss.
    fn registry_ex(&self, sql: &str, params: impl rusqlite::Params) -> Result<usize> {
        let changed = self.ex(sql, params)?;
        if changed != 0 {
            self.registry_revision
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(changed)
    }

    /// Compare only on the daemon's writer connection. data_version changes
    /// for *other* writers, including in-place legacy repairs, not our own
    /// unrelated Session writes. Never infer freshness from timestamps alone.
    pub(crate) fn tool_search_fingerprint(&self) -> Result<(i64, u64)> {
        let external = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?;
        Ok((
            external,
            self.registry_revision
                .load(std::sync::atomic::Ordering::Relaxed),
        ))
    }

    #[cfg(test)]
    pub(crate) fn inject_topic_human_answer_receipt_commit_failure_for_test(&self) -> Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE topic_answer_commit_parent (id TEXT PRIMARY KEY);
             CREATE TABLE topic_answer_commit_child (
                 parent_id TEXT NOT NULL REFERENCES topic_answer_commit_parent(id)
                     DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TRIGGER topic_answer_commit_failure
             AFTER INSERT ON messages
             WHEN NEW.generated_by = 'topic_human_answer'
             BEGIN
                 INSERT INTO topic_answer_commit_child(parent_id) VALUES ('missing');
             END;",
        )?;
        Ok(())
    }

    /// `prepare` through the connection's statement cache.
    fn ps(&self, sql: &str) -> Result<rusqlite::CachedStatement<'_>> {
        Ok(self.conn.prepare_cached(sql)?)
    }

    fn row_session(r: &rusqlite::Row) -> rusqlite::Result<SessionInfo> {
        Ok(SessionInfo {
            id: r.get("id")?,
            forked_from: r.get("forked_from")?,
            fork_point_seq: r.get("fork_point_seq")?,
            name: r.get("name")?,
            model: r.get("model")?,
            reasoning_effort: r.get("reasoning_effort")?,
            created_at: r.get("created_at")?,
            updated_at: r.get("updated_at")?,
            cwd: r.get("cwd")?,
            // Only the list query adds these.
            message_count: r.get("message_count").unwrap_or(0),
            preview: r
                .get::<_, Option<String>>("preview")
                .ok()
                .flatten()
                .map(|p| {
                    let first = p.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
                    let mut out: String = first.trim().chars().take(80).collect();
                    if first.trim().chars().count() > 80 {
                        out.push('…');
                    }
                    out
                }),
            last_run_status: r.get("last_run_status").ok().flatten(),
            pinned: r.get::<_, i64>("pinned").unwrap_or(0) != 0,
            archived: r.get::<_, i64>("archived").unwrap_or(0) != 0,
            tags: r
                .get::<_, String>("tags")
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default(),
            instructions: r.get("instructions").ok().flatten(),
        })
    }
    fn row_msg(r: &rusqlite::Row) -> rusqlite::Result<MessageInfo> {
        Ok(MessageInfo {
            generated_by: r
                .as_ref()
                .column_index("generated_by")
                .ok()
                .map(|index| r.get::<_, Option<String>>(index))
                .transpose()?
                .flatten(),
            id: r.get("id")?,
            session_id: r.get("session_id")?,
            seq: r.get("seq")?,
            role: r.get("role")?,
            content: r.get("content")?,
            created_at: r.get("created_at")?,
            meta: r.get("meta").ok().flatten(),
        })
    }

    pub fn create_session(&self, name: Option<String>) -> Result<SessionInfo> {
        let id = uuid::Uuid::new_v4().to_string();
        let t = now();
        let name = name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_SESSION_NAME.into());
        self.ex(
            "INSERT INTO sessions(id,name,created_at,updated_at) VALUES(?1,?2,?3,?3)",
            params![id, name, t],
        )?;
        self.get_session(&id)?.context("session vanished")
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {SESSION_SUMMARY} FROM sessions s WHERE deleted_at IS NULL ORDER BY archived, pinned DESC, updated_at DESC"
            ))?;
        let rows = stmt
            .query_map([], Self::row_session)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_sessions_page(
        &self,
        limit: Option<usize>,
        cursor: Option<&str>,
        query: Option<&str>,
        archived: Option<bool>,
    ) -> Result<SessionListPage> {
        let limit = limit
            .unwrap_or(SESSION_LIST_PAGE_DEFAULT)
            .clamp(1, SESSION_LIST_PAGE_MAX);
        let mut conditions = vec!["s.deleted_at IS NULL".to_string()];
        let mut filter_params = Vec::new();
        if let Some(archived) = archived {
            filter_params.push(rusqlite::types::Value::Integer(archived as i64));
            conditions.push(format!("s.archived = ?{}", filter_params.len()));
        }
        let query = query.map(str::trim).filter(|query| !query.is_empty());
        if let Some(query) = query {
            filter_params.push(rusqlite::types::Value::Text(query.to_lowercase()));
            let parameter = filter_params.len();
            conditions.push(format!(
                "(instr(s.id, ?{parameter}) = 1 OR instr(formless_catalog_lower(s.name), ?{parameter}) > 0
                  OR instr(formless_catalog_lower(COALESCE(s.preview, '')), ?{parameter}) > 0
                  OR EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(s.tags) THEN s.tags ELSE '[]' END) tag
                             WHERE tag.type = 'text' AND instr('#' || formless_catalog_lower(tag.value), ?{parameter}) > 0))"
            ));
        }
        let filters = conditions.join(" AND ");
        let count_sql = format!("SELECT COUNT(*) FROM sessions s WHERE {filters}");
        let total =
            self.conn
                .query_row(&count_sql, params_from_iter(filter_params.iter()), |row| {
                    row.get(0)
                })?;

        let mut conditions = vec![filters];
        let mut page_params = filter_params;
        if let Some(cursor) = cursor {
            let cursor = SessionListCursor::decode(cursor)?;
            let archived_param = page_params.len() + 1;
            page_params.push(rusqlite::types::Value::Integer(cursor.archived));
            let pinned_param = page_params.len() + 1;
            page_params.push(rusqlite::types::Value::Integer(cursor.pinned));
            let updated_at_param = page_params.len() + 1;
            page_params.push(rusqlite::types::Value::Text(cursor.updated_at));
            let id_param = page_params.len() + 1;
            page_params.push(rusqlite::types::Value::Text(cursor.id));
            conditions.push(format!(
                "(s.archived > ?{archived_param} OR \
                 (s.archived = ?{archived_param} AND s.pinned < ?{pinned_param}) OR \
                 (s.archived = ?{archived_param} AND s.pinned = ?{pinned_param} AND s.updated_at < ?{updated_at_param}) OR \
                 (s.archived = ?{archived_param} AND s.pinned = ?{pinned_param} AND s.updated_at = ?{updated_at_param} AND s.id > ?{id_param}))"
            ));
        }
        let limit_param = page_params.len() + 1;
        page_params.push(rusqlite::types::Value::Integer((limit + 1) as i64));
        let sql = format!(
            "SELECT {SESSION_SUMMARY} FROM sessions s WHERE {} \
             ORDER BY s.archived, s.pinned DESC, s.updated_at DESC, s.id LIMIT ?{limit_param}",
            conditions.join(" AND ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut sessions = stmt
            .query_map(params_from_iter(page_params.iter()), Self::row_session)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next_cursor = if sessions.len() > limit {
            sessions.pop();
            sessions.last().map(SessionListCursor::encode)
        } else {
            None
        };
        let resume_id =
            if cursor.is_none() && query.is_none() && archived.is_none() && next_cursor.is_some() {
                self.session_list_resume_id()?
            } else {
                None
            };
        Ok(SessionListPage {
            sessions,
            total,
            next_cursor,
            resume_id,
        })
    }

    /// A pinned prefix can fill the page. Seek just the newest row in each
    /// pin group, preferring the last equal timestamp in full catalog order
    /// (greatest id within a group, unpinned across groups), as TUI max_by does.
    fn session_list_resume_id(&self) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, updated_at FROM sessions
             WHERE archived=0 AND pinned=?1 AND deleted_at IS NULL
               AND updated_at=(SELECT MAX(updated_at) FROM sessions
                               WHERE archived=0 AND pinned=?1 AND deleted_at IS NULL)
             ORDER BY id DESC LIMIT 1",
        )?;
        let mut latest = |pinned: bool| {
            stmt.query_row([pinned], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()
        };
        Ok([latest(true)?, latest(false)?]
            .into_iter()
            .flatten()
            .max_by(|a, b| a.1.cmp(&b.1))
            .map(|(id, _)| id))
    }

    pub(crate) fn count_sessions(&self) -> Result<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sessions WHERE deleted_at IS NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionInfo>> {
        let mut stmt = self.ps("SELECT * FROM sessions WHERE id=?1")?;
        let mut rows = stmt.query_map(params![id], Self::row_session)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn rename_session(&self, id: &str, name: &str) -> Result<Option<SessionInfo>> {
        self.ex(
            "UPDATE sessions SET name=?2, updated_at=?3, name_source=NULL WHERE id=?1",
            params![id, name, now()],
        )?;
        self.get_session(id)
    }

    /// Auto-naming: rename only while the Session still has the default
    /// name or a provisional (heuristic) one, so a user rename that raced
    /// the namer always wins and a model name is final. `source` is
    /// "heuristic" or "model" (#871). Leaves `updated_at` alone (naming is
    /// not activity). Returns the Session when the rename changed it.
    pub fn auto_name_session(
        &self,
        id: &str,
        name: &str,
        source: &str,
    ) -> Result<Option<SessionInfo>> {
        let n = self.ex(
            "UPDATE sessions SET name=?2, name_source=?4
             WHERE id=?1 AND (name=?3 OR name_source='heuristic')
               AND NOT (name=?2 AND name_source IS ?4)",
            params![id, name, DEFAULT_SESSION_NAME, source],
        )?;
        if n == 0 {
            return Ok(None);
        }
        self.get_session(id)
    }

    /// Whether the Session's name may still be set automatically: the
    /// default name, or a provisional heuristic one.
    pub fn name_is_provisional(&self, id: &str) -> Result<bool> {
        use rusqlite::OptionalExtension;
        Ok(self
            .conn
            .query_row(
                "SELECT name=?2 OR name_source IS 'heuristic' FROM sessions WHERE id=?1",
                params![id, DEFAULT_SESSION_NAME],
                |r| r.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// Sessions with a provisional name, most recent first: what the naming
    /// model renames once it is installed (#871).
    pub fn provisionally_named_sessions(&self, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self.ps("SELECT id FROM sessions WHERE deleted_at IS NULL
             AND (name=?2 OR name_source='heuristic') ORDER BY updated_at DESC LIMIT ?1")?;
        let ids = stmt
            .query_map(params![limit as i64, DEFAULT_SESSION_NAME], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(ids)
    }

    pub(crate) fn mark_comparison_fork(&self, id: &str, group: &str) -> Result<SessionInfo> {
        let changed = self.ex(
            "UPDATE sessions SET tags=json_insert(tags,'$[#]',?2) WHERE id=?1 AND forked_from IS NOT NULL",
            params![id, format!("comparison:{group}")],
        )?;
        anyhow::ensure!(changed == 1, "fork disappeared");
        self.get_session(id)?.context("fork disappeared")
    }

    pub(crate) fn is_comparison_fork(&self, id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions s WHERE s.id=?1 AND s.forked_from IS NOT NULL
             AND EXISTS(SELECT 1 FROM json_each(s.tags) WHERE value GLOB 'comparison:cmp1:*'))",
            [id],
            |row| row.get(0),
        )?)
    }

    /// Normalised tags: trimmed, lowercase, without `#`, unique, sorted.
    pub fn set_session_tags(&self, id: &str, tags: &[String]) -> Result<Option<SessionInfo>> {
        let mut clean: Vec<String> = tags
            .iter()
            .map(|t| t.trim().trim_start_matches('#').to_lowercase())
            .filter(|t| !t.is_empty() && !t.starts_with("comparison:cmp1:"))
            .collect();
        // Only admission creates comparison provenance. Ordinary tag edits
        // must neither remove the marker nor turn other forks into comparisons.
        if let Some(session) = self.get_session(id)? {
            if session.forked_from.is_some() {
                clean.extend(
                    session
                        .tags
                        .into_iter()
                        .filter(|tag| tag.starts_with("comparison:cmp1:")),
                );
            }
        }
        clean.sort();
        clean.dedup();
        self.ex(
            "UPDATE sessions SET tags=?2 WHERE id=?1",
            params![id, serde_json::to_string(&clean)?],
        )?;
        self.get_session(id)
    }

    /// Exact role pins, including archived and soft-deleted Sessions which
    /// can still be restored. Do not use the paginated visible Session list.
    pub fn role_references(&self, role: &str) -> Result<Vec<String>> {
        let mut stmt = self.ps(
            "SELECT 'Session', id, COALESCE(NULLIF(name,''),id) FROM sessions WHERE model=?1
             UNION ALL SELECT 'template', name, name FROM session_templates WHERE model=?1
             ORDER BY 1,2",
        )?;
        let rows = stmt.query_map(params![format!("role:{role}")], |r| {
            let kind: String = r.get(0)?;
            let id: String = r.get(1)?;
            let label: String = r.get(2)?;
            Ok(if kind == "Session" {
                format!("Session {label:?} ({id})")
            } else {
                format!("template {label:?}")
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_template(&self, t: &TemplateInfo) -> Result<()> {
        self.ex(
            "INSERT OR REPLACE INTO session_templates
               (name, model, reasoning_effort, instructions, cwd, first_message, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                t.name,
                t.model,
                t.reasoning_effort,
                t.instructions,
                t.cwd,
                t.first_message,
                now()
            ],
        )?;
        Ok(())
    }

    pub fn list_templates(&self) -> Result<Vec<TemplateInfo>> {
        let mut stmt = self.ps(
            "SELECT name, model, reasoning_effort, instructions, cwd, first_message
             FROM session_templates ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(TemplateInfo {
                name: r.get(0)?,
                model: r.get(1)?,
                reasoning_effort: r.get(2)?,
                instructions: r.get(3)?,
                cwd: r.get(4)?,
                first_message: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether a template of that name existed.
    pub fn delete_template(&self, name: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM session_templates WHERE name=?1", params![name])?
            > 0)
    }

    /// Blank instructions clear them.
    pub fn set_session_instructions(
        &self,
        id: &str,
        instructions: Option<&str>,
    ) -> Result<Option<SessionInfo>> {
        let text = instructions.map(str::trim).filter(|t| !t.is_empty());
        self.ex(
            "UPDATE sessions SET instructions=?2 WHERE id=?1",
            params![id, text],
        )?;
        self.get_session(id)
    }

    /// Archiving doesn't count as activity either.
    pub fn set_session_archived(&self, id: &str, archived: bool) -> Result<Option<SessionInfo>> {
        self.ex(
            "UPDATE sessions SET archived=?2 WHERE id=?1",
            params![id, archived as i64],
        )?;
        self.get_session(id)
    }

    /// Pinning doesn't count as activity: `updated_at` stays.
    pub fn set_session_pinned(&self, id: &str, pinned: bool) -> Result<Option<SessionInfo>> {
        self.ex(
            "UPDATE sessions SET pinned=?2 WHERE id=?1",
            params![id, pinned as i64],
        )?;
        self.get_session(id)
    }

    pub fn set_session_cwd(&self, id: &str, cwd: Option<&str>) -> Result<Option<SessionInfo>> {
        self.ex(
            "UPDATE sessions SET cwd=?2, updated_at=?3 WHERE id=?1",
            params![id, cwd, now()],
        )?;
        self.get_session(id)
    }

    pub fn set_session_model(
        &self,
        id: &str,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<Option<SessionInfo>> {
        self.ex(
            "UPDATE sessions SET model=?2, reasoning_effort=?3, updated_at=?4 WHERE id=?1",
            params![id, model, effort, now()],
        )?;
        self.get_session(id)
    }

    fn note_rewrite(&self) {
        self.rewrites
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Hide a Session for its undo window (SPEC §5.1).
    pub fn soft_delete_session(&self, id: &str) -> Result<bool> {
        Ok(self.mark_session_deleted(id)?.is_some())
    }

    pub(crate) fn mark_session_deleted(&self, id: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row(
            "UPDATE sessions SET deleted_at=?2 WHERE id=?1 AND deleted_at IS NULL RETURNING deleted_at",
            params![id, now()], |row| row.get(0),
        ).optional()?)
    }

    pub(crate) fn session_deletion_matches(&self, id: &str, stamp: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND deleted_at=?2)",
            params![id, stamp],
            |row| row.get(0),
        )?)
    }

    /// Undo a soft delete still in its window.
    pub fn restore_session(&self, id: &str) -> Result<Option<SessionInfo>> {
        if self.ex(
            "UPDATE sessions SET deleted_at=NULL WHERE id=?1 AND deleted_at IS NOT NULL",
            params![id],
        )? == 0
        {
            return Ok(None);
        }
        self.get_session(id)
    }

    /// Whether a Session is soft-deleted (waiting out its undo window).
    pub fn session_deleted(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT deleted_at IS NOT NULL FROM sessions WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap_or(false))
    }

    /// Soft-deleted Sessions whose window ended before `cutoff` (RFC 3339).
    pub fn sessions_deleted_before(&self, cutoff: &str) -> Result<Vec<String>> {
        Ok(self
            .expired_session_deletions(cutoff)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    pub(crate) fn expired_session_deletions(&self, cutoff: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.ps("SELECT id, deleted_at FROM sessions WHERE deleted_at <= ?1")?;
        let rows = stmt
            .query_map([cutoff], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub(crate) fn topic_session_family(&self, id: &str) -> Result<Vec<String>> {
        let descendants = self
            .conn
            .prepare(
                "WITH RECURSIVE family(id) AS (SELECT ?1 UNION
                 SELECT s.id FROM sessions s JOIN family f ON s.parent_session_id=f.id
                 WHERE s.session_kind='topic_attempt' OR EXISTS(
                   SELECT 1 FROM topics child JOIN topics parent ON child.parent_topic_id=parent.id
                   WHERE child.topic_session_id=s.id AND parent.topic_session_id=f.id))
                 SELECT id FROM family",
            )?
            .query_map([id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(descendants)
    }

    pub fn delete_session(&self, id: &str) -> Result<bool> {
        self.note_rewrite();
        self.transaction(|st| {
            let descendants=st.topic_session_family(id)?;
            let mut deleted=false;
            for session_id in descendants {
                st.ex("DELETE FROM topics WHERE source_session_id=?1 AND status IN ('pending_approval','rejected')",params![session_id])?;
                st.ex("DELETE FROM run_files WHERE session_id=?1 OR run_id IN (SELECT id FROM runs WHERE session_id=?1)", params![session_id])?;
                st.ex("DELETE FROM run_recaps WHERE session_id=?1 OR run_id IN (SELECT id FROM runs WHERE session_id=?1)",params![session_id])?;
                st.ex("DELETE FROM session_plan_revisions WHERE session_id=?1",params![session_id])?;
                st.remove_session_unicode_search_index(&session_id)?;
                let changed=st.ex("DELETE FROM sessions WHERE id=?1",params![session_id])?>0;
                deleted|=session_id==id && changed;
            }
            Ok(deleted)
        })
    }

    /// Remove every Session and its owned artifacts from this stored profile.
    pub fn delete_all_sessions(&self) -> Result<usize> {
        let mut statement = self.conn.prepare("SELECT id FROM sessions ORDER BY id")?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut removed = 0;
        for id in ids {
            crate::artifacts::remove_for_session(self, &id)?;
            if self.delete_session(&id)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub(crate) fn plan_profile_path_rebases(
        &self,
        source_data_root: &Path,
        destination_data_root: &Path,
    ) -> Result<Vec<ProfilePathRebase>> {
        match std::fs::symlink_metadata(source_data_root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).context("inspect source profile data directory"),
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                anyhow::bail!(
                    "source profile data path is not a real directory: {source_data_root:?}"
                )
            }
            Ok(_) => {}
        }
        let root = crate::artifact_delete::Root::open(source_data_root)
            .context("open source profile data directory")?;
        let destination_root = std::path::absolute(destination_data_root)?;
        let mut rebases = Vec::new();
        for (id, old_path, _, _) in self.list_artifacts()? {
            let relative = match root.relative(Path::new(&old_path)) {
                Ok(relative) if relative.starts_with("artifacts") => relative,
                Ok(_) => continue,
                Err(error) if crate::artifact_delete::rejection(&error).is_some() => continue,
                Err(error) => return Err(error).context("plan profile artifact paths"),
            };
            let new_path = destination_root
                .join(relative)
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("transferred artifact path is not valid UTF-8"))?;
            if new_path != old_path {
                rebases.push(ProfilePathRebase::Artifact {
                    id,
                    old_path,
                    new_path,
                });
            }
        }
        let skill_versions = self
            .conn
            .prepare("SELECT skill_id, version, path FROM skill_versions")?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (skill_id, version, old_path) in skill_versions {
            let relative = match root.relative(Path::new(&old_path)) {
                Ok(relative) if relative.starts_with("skills") => relative,
                Ok(_) => continue,
                Err(error) if crate::artifact_delete::rejection(&error).is_some() => continue,
                Err(error) => return Err(error).context("plan profile skill paths"),
            };
            let new_path = destination_root
                .join(relative)
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("transferred skill path is not valid UTF-8"))?;
            if new_path != old_path {
                rebases.push(ProfilePathRebase::Skill {
                    skill_id,
                    version,
                    old_path,
                    new_path,
                });
            }
        }
        Ok(rebases)
    }

    pub(crate) fn apply_profile_path_rebases(
        &self,
        rebases: &[ProfilePathRebase],
    ) -> Result<usize> {
        if rebases.is_empty() {
            return Ok(0);
        }
        self.transaction(|store| {
            for rebase in rebases {
                let updated = match rebase {
                    ProfilePathRebase::Artifact {
                        id,
                        old_path,
                        new_path,
                    } => store.conn.execute(
                        "UPDATE artifacts SET path=?3 WHERE id=?1 AND path=?2",
                        params![id, old_path, new_path],
                    )?,
                    ProfilePathRebase::Skill {
                        skill_id,
                        version,
                        old_path,
                        new_path,
                    } => store.conn.execute(
                        "UPDATE skill_versions SET path=?4 WHERE skill_id=?1 AND version=?2 AND path=?3",
                        params![skill_id, version, old_path, new_path],
                    )?,
                };
                anyhow::ensure!(
                    updated == 1,
                    "profile path record changed while profile was being transferred"
                );
            }
            Ok(rebases.len())
        })
    }

    pub(crate) fn read_transaction<T>(&self, action: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        if !self.conn.is_autocommit() {
            return action(self);
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Deferred,
        )?;
        let result = action(self)?;
        tx.commit()?;
        Ok(result)
    }

    /// Validate and consume a Run's inputs under one SQLite write boundary.
    pub(crate) fn transaction<T>(&self, action: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        struct Guard<'a> {
            conn: &'a Connection,
            rollback: String,
            commit: String,
            done: bool,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if !self.done {
                    let _ = self.conn.execute_batch(&self.rollback);
                }
            }
        }
        let outer = self.conn.is_autocommit();
        let name = format!("fl_{}", uuid::Uuid::new_v4().simple());
        let (begin, commit, rollback) = if outer {
            (
                "BEGIN IMMEDIATE".to_string(),
                "COMMIT".to_string(),
                "ROLLBACK".to_string(),
            )
        } else {
            (
                format!("SAVEPOINT {name}"),
                format!("RELEASE {name}"),
                format!("ROLLBACK TO {name}; RELEASE {name}"),
            )
        };
        self.conn
            .execute_batch(&begin)
            .map_err(|error| self.normalize_write_error(error.into()))?;
        let mut guard = Guard {
            conn: &self.conn,
            rollback,
            commit,
            done: false,
        };
        let result = action(self).map_err(|error| self.normalize_write_error(error))?;
        self.conn
            .execute_batch(&guard.commit)
            .map_err(|error| self.normalize_write_error(error.into()))?;
        guard.done = true;
        Ok(result)
    }
    pub(crate) fn preview_copy(&self) -> Result<Self> {
        let mut copy = Self::open_in_memory()?;
        copy.artifact_root = self.artifact_root.clone();
        {
            let backup = rusqlite::backup::Backup::new(&self.conn, &mut copy.conn)?;
            backup.run_to_completion(128, std::time::Duration::ZERO, None)?;
        }
        Ok(copy)
    }
    pub(crate) fn add_unicode_search_index(&self, rowid: i64, content: &str) -> Result<()> {
        let grams = unicode_search_tokens(content);
        if !grams.is_empty() {
            self.conn.execute(
                "INSERT INTO messages_unicode_fts(rowid,grams) VALUES(?1,?2)",
                params![rowid, grams.join(" ")],
            )?;
        }
        Ok(())
    }

    pub(crate) fn remove_unicode_search_index(&self, rowid: i64, content: &str) -> Result<()> {
        let grams = unicode_search_tokens(content);
        if !grams.is_empty() {
            self.conn.execute(
                "INSERT INTO messages_unicode_fts(messages_unicode_fts,rowid,grams)
                 VALUES('delete',?1,?2)",
                params![rowid, grams.join(" ")],
            )?;
        }
        Ok(())
    }

    fn remove_unicode_search_index_by_rowid(&self, rowid: i64) -> Result<()> {
        self.conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS temp.messages_unicode_fts_vocab
             USING fts5vocab(main, messages_unicode_fts, 'instance');",
        )?;
        let terms = {
            let mut statement = self.conn.prepare(
                "SELECT DISTINCT term FROM temp.messages_unicode_fts_vocab WHERE doc=?1 ORDER BY term",
            )?;
            let rows = statement.query_map([rowid], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if !terms.is_empty() {
            self.conn.execute(
                "INSERT INTO messages_unicode_fts(messages_unicode_fts,rowid,grams)
                 VALUES('delete',?1,?2)",
                params![rowid, terms.join(" ")],
            )?;
        }
        Ok(())
    }

    fn remove_session_unicode_search_index(&self, session_id: &str) -> Result<()> {
        let mut statement = self
            .conn
            .prepare("SELECT rowid,content FROM messages WHERE session_id=?1")?;
        let mut rows = statement.query(params![session_id])?;
        while let Some(row) = rows.next()? {
            let rowid: i64 = row.get(0)?;
            let content: String = row.get(1)?;
            self.remove_unicode_search_index(rowid, &content)?;
        }
        Ok(())
    }

    pub fn append_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<MessageInfo> {
        self.append_message_meta(session_id, role, content, None)
    }

    pub fn append_message_meta(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        meta: Option<String>,
    ) -> Result<MessageInfo> {
        self.append_message_generated(session_id, role, content, meta, None)
    }
    pub(crate) fn append_message_generated(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        meta: Option<String>,
        generated_by: Option<&str>,
    ) -> Result<MessageInfo> {
        let id = uuid::Uuid::new_v4().to_string();
        let t = now();
        // One write transaction, taken up front (IMMEDIATE): the next seq is
        // computed inside the INSERT itself, so two writers can never pick
        // the same one, and the session's timestamp moves with the message.
        self.transaction(|st| {
        let tx=&st.conn;
        let seq: i64 = tx
            .prepare_cached(
                "INSERT INTO messages(id,session_id,seq,role,content,created_at,meta,generated_by) \
                 SELECT ?1, ?2, COALESCE(MAX(seq),0)+1, ?3, ?4, ?5, ?6, ?7 FROM messages WHERE session_id=?2 \
                 RETURNING seq",
            )?
            .query_row(params![id, session_id, role, content, t, meta,generated_by], |r| r.get(0))?;
        st.add_unicode_search_index(tx.last_insert_rowid(), content)?;
        tx.prepare_cached("UPDATE sessions SET updated_at=?2 WHERE id=?1")?
            .execute(params![session_id, t])?;
        Ok(MessageInfo {
            generated_by:generated_by.map(str::to_owned),
            id,
            session_id: session_id.into(),
            seq,
            role: role.into(),
            content: content.into(),
            created_at: t,
            meta,
        })
        })
    }

    pub(crate) fn mark_steering_context_included(
        &self,
        session_id: &str,
        run_id: &str,
        through_seq: i64,
        included_steer_message_ids: &[String],
        resumed_from: Option<&str>,
        step: i64,
    ) -> Result<bool> {
        if included_steer_message_ids.is_empty() {
            return Ok(false);
        }
        self.transaction(|st| {
            let messages = {
                let mut statement = st.conn.prepare(
                    "SELECT meta FROM messages WHERE session_id=?1 AND id=?2 AND seq<=?3 AND role='user' AND meta IS NOT NULL",
                )?;
                let mut messages = Vec::new();
                for id in included_steer_message_ids {
                    if let Some(meta) = statement
                        .query_row(params![session_id, id, through_seq], |row| {
                            row.get::<_, String>(0)
                        })
                        .optional()?
                    {
                        messages.push((id, meta));
                    }
                }
                messages
            };
            let mut changed = false;
            for (id, metadata) in messages {
                let Ok(mut meta) = serde_json::from_str::<Value>(&metadata) else {
                    continue;
                };
                let Some(steer) = meta.get_mut("steer").and_then(Value::as_object_mut) else {
                    continue;
                };
                let steer_run_id = steer.get("run_id").and_then(Value::as_str);
                let belongs_to_run = steer_run_id == Some(run_id)
                    || resumed_from.is_some_and(|previous| steer_run_id == Some(previous));
                if !belongs_to_run
                    || steer.get("context_included").and_then(Value::as_bool) == Some(true)
                {
                    continue;
                }
                steer.insert("run_id".into(), json!(run_id));
                steer.insert("step".into(), json!(step));
                steer.insert("context_included".into(), json!(true));
                changed |= st.ex(
                    "UPDATE messages SET meta=?3 WHERE session_id=?1 AND id=?2",
                    params![session_id, id, meta.to_string()],
                )? > 0;
            }
            if changed {
                st.note_rewrite();
            }
            Ok(changed)
        })
    }

    pub(crate) fn rebind_pending_steers_for_resume(
        &self,
        session_id: &str,
        previous_run_id: &str,
        run_id: &str,
        candidate_ids: &[String],
    ) -> Result<bool> {
        if candidate_ids.is_empty() || previous_run_id == run_id {
            return Ok(false);
        }
        self.transaction(|st| {
            let messages = {
                let mut statement = st.conn.prepare(
                    "SELECT meta FROM messages WHERE session_id=?1 AND id=?2 AND role='user' AND meta IS NOT NULL",
                )?;
                let mut messages = Vec::new();
                for id in candidate_ids {
                    if let Some(meta) = statement
                        .query_row(params![session_id, id], |row| row.get::<_, String>(0))
                        .optional()?
                    {
                        messages.push((id, meta));
                    }
                }
                messages
            };
            let mut changed = false;
            for (id, metadata) in messages {
                let Ok(mut meta) = serde_json::from_str::<Value>(&metadata) else {
                    continue;
                };
                let Some(steer) = meta.get_mut("steer").and_then(Value::as_object_mut) else {
                    continue;
                };
                if steer.get("run_id").and_then(Value::as_str) != Some(previous_run_id)
                    || steer.get("context_included").and_then(Value::as_bool) == Some(true)
                    || steer.get("step").is_some_and(|step| !step.is_null())
                {
                    continue;
                }
                if !steer.contains_key("origin_run_id") {
                    steer.insert("origin_run_id".into(), json!(previous_run_id));
                }
                steer.insert("run_id".into(), json!(run_id));
                changed |= st.ex(
                    "UPDATE messages SET meta=?3 WHERE session_id=?1 AND id=?2",
                    params![session_id, id, meta.to_string()],
                )? > 0;
            }
            if changed {
                st.note_rewrite();
            }
            Ok(changed)
        })
    }

    pub fn list_messages(&self, session_id: &str) -> Result<Vec<MessageInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM messages WHERE session_id=?1 ORDER BY seq")?;
        let rows = stmt
            .query_map(params![session_id], Self::row_msg)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Newest transcript sequence without decoding any message bodies.
    pub(crate) fn last_message_seq(&self, session_id: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM messages WHERE session_id=?1",
            params![session_id],
            |row| row.get(0),
        )?)
    }

    /// The same newest user row as reversing a Session transcript, including
    /// empty content. Compare and retry need its identity, sequence, and text.
    pub(crate) fn last_user_message(
        &self,
        session_id: &str,
    ) -> Result<Option<(String, i64, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, seq, content FROM messages WHERE session_id=?1 AND role='user'
             ORDER BY seq DESC, rowid DESC LIMIT 1",
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?)
    }

    pub(crate) fn model_comparison_context(
        &self,
        session_id: &str,
    ) -> Result<(i64, Option<(i64, String)>)> {
        let messages = self.list_messages(session_id)?;
        let snapshot_up_to = Self::completed_turn_boundary(&messages)?;
        let last_standalone_user = messages
            .iter()
            .rev()
            .find(|message| Self::is_standalone_user_message(message))
            .map(|message| (message.seq, message.content.clone()));
        Ok((snapshot_up_to, last_standalone_user))
    }

    fn is_standalone_user_message(message: &MessageInfo) -> bool {
        Self::is_comparison_turn_start(message) && message.generated_by.is_none()
    }

    fn is_comparison_turn_start(message: &MessageInfo) -> bool {
        message.role == "user" && !Self::is_steer_message(message)
    }

    fn is_steer_message(message: &MessageInfo) -> bool {
        message
            .meta
            .as_deref()
            .and_then(|meta| serde_json::from_str::<Value>(meta).ok())
            .is_some_and(|meta| meta.get("steer").is_some_and(|steer| !steer.is_null()))
    }

    fn comparison_tool_call_ids(message: &MessageInfo) -> Result<Option<Vec<String>>> {
        if message.role != "assistant"
            || !message
                .meta
                .as_deref()
                .is_some_and(|meta| meta.contains("\"tool_calls\""))
        {
            return Ok(None);
        }
        let meta: Value = serde_json::from_str(message.meta.as_deref().unwrap_or("{}"))?;
        let Some(calls) = meta["tool_calls"]
            .as_array()
            .filter(|calls| !calls.is_empty())
        else {
            return Ok(None);
        };
        let ids = calls
            .iter()
            .map(|call| call["id"].as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .context("comparison snapshot found a tool call without an id")?;
        Ok(Some(ids))
    }

    fn assistant_response_was_truncated(message: &MessageInfo) -> bool {
        message.role == "assistant"
            && message
                .meta
                .as_deref()
                .and_then(|meta| serde_json::from_str::<Value>(meta).ok())
                .is_some_and(|meta| {
                    meta["truncated"] == true
                        || meta["stop_reason"] == "model_context_window_exceeded"
                        || meta["stop_reason"] == "max_tokens"
                })
    }

    fn completed_turn_boundary(messages: &[MessageInfo]) -> Result<i64> {
        let mut safe_up_to = 0;
        let mut turn_open = false;
        let mut pending_tool_calls = BTreeSet::new();

        for message in messages {
            if Self::assistant_response_was_truncated(message) {
                return Ok(safe_up_to);
            }

            if Self::is_comparison_turn_start(message) {
                if turn_open {
                    return Ok(safe_up_to);
                }
                turn_open = true;
            }

            if let Some(call_ids) = Self::comparison_tool_call_ids(message)? {
                if !pending_tool_calls.is_empty() {
                    return Ok(safe_up_to);
                }
                turn_open = true;
                pending_tool_calls.extend(call_ids);
                continue;
            }

            if message.role == "tool" {
                if let Some(call_id) = message
                    .meta
                    .as_deref()
                    .and_then(|meta| serde_json::from_str::<Value>(meta).ok())
                    .and_then(|meta| meta["tool_call_id"].as_str().map(str::to_owned))
                {
                    pending_tool_calls.remove(&call_id);
                }
                continue;
            }

            if message.role == "system-note" {
                if !turn_open && pending_tool_calls.is_empty() {
                    safe_up_to = message.seq;
                }
                continue;
            }

            if message.role == "assistant" {
                let paused = message
                    .meta
                    .as_deref()
                    .and_then(|meta| serde_json::from_str::<Value>(meta).ok())
                    .is_some_and(|meta| meta["stop_reason"].as_str() == Some("pause_turn"));
                if paused {
                    turn_open = true;
                    continue;
                }
                if !pending_tool_calls.is_empty() {
                    return Ok(safe_up_to);
                }
                safe_up_to = message.seq;
                turn_open = false;
            }
        }

        Ok(safe_up_to)
    }

    /// Suggest-name prompt: the latest four nonblank user rows, in transcript
    /// order. Step through a single SQL snapshot rather than materializing
    /// unrelated messages or retaining unbounded user text.
    pub(crate) fn recent_user_naming_input(&self, session_id: &str) -> Result<String> {
        const LIMIT: usize = 4;
        const MAX_CHARS: usize = 2000;
        let mut stmt = self.ps(
            "SELECT content FROM messages WHERE session_id=?1 AND role='user'
             ORDER BY seq DESC, rowid DESC",
        )?;
        let mut rows = stmt.query(params![session_id])?;
        let mut recent = Vec::with_capacity(LIMIT);
        while recent.len() < LIMIT {
            let Some(row) = rows.next()? else { break };
            let text = row.get_ref(0)?.as_str()?;
            if !text.trim().is_empty() {
                recent.push(text.chars().take(MAX_CHARS).collect::<String>());
            }
        }
        recent.reverse();
        Ok(recent.join("\n").chars().take(MAX_CHARS).collect())
    }

    /// One Session-scoped message, using the same row/metadata conversion as
    /// transcript reads. Unrelated rows are deliberately not decoded here.
    pub fn get_message(&self, session_id: &str, message_id: &str) -> Result<Option<MessageInfo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM messages WHERE session_id=?1 AND id=?2",
                params![session_id, message_id],
                Self::row_msg,
            )
            .optional()?)
    }

    pub(crate) fn topic_suggestion_source(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::main_topic_suggestions::SuggestionSource>> {
        use crate::main_topic_suggestions::SuggestionSource;
        let active: Option<(String, Option<String>)> = self
            .ps("SELECT session_kind, topic_id FROM sessions WHERE id=?1 AND deleted_at IS NULL")?
            .query_row(params![session_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        match active {
            Some((kind, Some(id))) if kind == "topic" => Ok(Some(SuggestionSource::Topic(id))),
            Some((kind, _)) if kind == "main" && self.is_main_chat(session_id)? => {
                Ok(Some(SuggestionSource::Main))
            }
            _ => Ok(None),
        }
    }

    pub(crate) fn recent_topic_messages(&self, session_id: &str) -> Result<Vec<Value>> {
        let mut stmt = self.ps(
            "SELECT id, seq, CASE WHEN length(CAST(content AS BLOB)) <= 4096 THEN content END
             FROM messages WHERE session_id=?1 AND role='user' AND generated_by IS NULL
             ORDER BY seq DESC LIMIT 8",
        )?;
        let mut rows = stmt
            .query_map(params![session_id], |row| {
                let content = row.get::<_, Option<String>>(2)?;
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "seq": row.get::<_, i64>(1)?,
                    "content_omitted": content.is_none(),
                    "content": content,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// Fork source prefix, decoded within the existing fork transaction.
    fn list_messages_up_to(&self, session_id: &str, limit: i64) -> Result<Vec<MessageInfo>> {
        let mut statement = self
            .conn
            .prepare("SELECT * FROM messages WHERE session_id=?1 AND seq<=?2 ORDER BY seq")?;
        let rows = statement
            .query_map(params![session_id, limit], Self::row_msg)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Read the last checkpoint and the messages covered by the next one from
    /// one snapshot. Callers format the transcript after releasing the reader.
    pub(crate) fn compaction_slice(
        &self,
        session_id: &str,
        through: i64,
    ) -> Result<(String, Vec<MessageInfo>)> {
        self.read_transaction(|st| {
            let (summary, after) = st.latest_checkpoint(session_id)?.unwrap_or_default();
            let mut stmt = st.conn.prepare(
                "SELECT * FROM messages WHERE session_id=?1 AND seq>?2 AND seq<=?3 ORDER BY seq",
            )?;
            let messages = stmt
                .query_map(params![session_id, after, through], Self::row_msg)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((summary, messages))
        })
    }

    /// Messages with `seq > after`, in order (incremental context builds).
    pub fn list_messages_after(&self, session_id: &str, after: i64) -> Result<Vec<MessageInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM messages WHERE session_id=?1 AND seq>?2 ORDER BY seq")?;
        let rows = stmt
            .query_map(params![session_id, after], Self::row_msg)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub(crate) fn transcript_mutation_revision(&self, session_id: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT transcript_mutation_revision FROM sessions WHERE id=?1",
            [session_id],
            |row| row.get(0),
        )?)
    }

    /// A bounded page immediately before `before`, returned in transcript order.
    pub(crate) fn list_messages_before_page(
        &self,
        session_id: &str,
        before: i64,
        limit: usize,
    ) -> Result<(Vec<MessageInfo>, bool)> {
        let limit = limit.max(1).min(i64::MAX as usize - 1) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT * FROM messages WHERE session_id=?1 AND seq<?2 ORDER BY seq DESC LIMIT ?3",
        )?;
        let mut rows = stmt
            .query_map(params![session_id, before, limit + 1], Self::row_msg)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_older = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        rows.reverse();
        Ok((rows, has_older))
    }

    /// The newest bounded transcript page, returned in transcript order.
    pub(crate) fn list_messages_tail_page(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<(Vec<MessageInfo>, bool)> {
        let limit = limit.max(1).min(i64::MAX as usize - 1) as i64;
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM messages WHERE session_id=?1 ORDER BY seq DESC LIMIT ?2")?;
        let mut rows = stmt
            .query_map(params![session_id, limit + 1], Self::row_msg)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_older = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        rows.reverse();
        Ok((rows, has_older))
    }

    /// Total characters of a Session's message contents, without loading
    /// them (routing's task-size signal).
    pub fn session_content_chars(&self, session_id: &str) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(LENGTH(content)),0) FROM messages WHERE session_id=?1",
            params![session_id],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Sum of top-level `attachments` array lengths for one Session.
    ///
    /// Selects only `meta` and steps one row at a time, so context usage
    /// does not materialize transcript content. Unreadable metadata and
    /// malformed JSON add nothing, matching `row_msg`. Any role counts.
    pub(crate) fn attachment_entry_count(&self, session_id: &str) -> Result<usize> {
        let mut statement =
            self.ps("SELECT meta FROM messages WHERE session_id=?1 AND meta IS NOT NULL")?;
        let mut rows = statement.query(params![session_id])?;
        let mut total = 0usize;
        while let Some(row) = rows.next()? {
            // Same conversion as `row_msg`: unreadable metadata is absence.
            let meta: Option<String> = row.get("meta").ok().flatten();
            if let Some(meta) = meta {
                if let Ok(value) = serde_json::from_str::<Value>(&meta) {
                    total += value["attachments"].as_array().map_or(0, Vec::len);
                }
            }
        }
        Ok(total)
    }

    /// Auto-naming text from user `content` in `seq` order. The scan ends at
    /// the first nontrivial row and keeps at most the first nonempty trimmed
    /// fallback plus that row.
    pub(crate) fn user_naming_text(&self, session_id: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT content FROM messages WHERE session_id=?1 AND role='user' ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![session_id], |row| row.get::<_, String>(0))?;
        crate::namer::try_naming_text_from_contents(rows).map_err(Into::into)
    }

    pub fn list_checkpoints(&self, session_id: &str) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.ps(
            "SELECT summary, up_to_seq FROM checkpoints WHERE session_id=?1 ORDER BY up_to_seq",
        )?;
        let rows = stmt
            .query_map(params![session_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn import_session(
        &self,
        name: &str,
        model: Option<String>,
        reasoning_effort: Option<String>,
        messages: &[(String, String, Option<String>)],
        checkpoints: &[(String, i64)],
    ) -> Result<SessionInfo> {
        let mut s = self.create_session(Some(name.to_string()))?;
        if model.is_some() || reasoning_effort.is_some() {
            s = self
                .set_session_model(&s.id, model, reasoning_effort)?
                .unwrap_or(s);
        }
        for (role, content, meta) in messages {
            self.append_message_meta(
                &s.id,
                role,
                content,
                sanitize_imported_message_meta(meta.as_deref()),
            )?;
        }
        for (summary, up_to) in checkpoints {
            self.save_checkpoint(&s.id, summary, *up_to)?;
        }
        self.get_session(&s.id).map(|o| o.unwrap_or(s))
    }

    pub fn import_chats(&self, tag: &str, chats: &[ImportedChat]) -> Result<Vec<SessionInfo>> {
        self.transaction(|store| {
            let tags = [tag.to_owned()];
            chats
                .iter()
                .map(|chat| {
                    let session = store.create_session(Some(chat.name.clone()))?;
                    for (role, content, meta) in &chat.messages {
                        store.append_message_meta(&session.id, role, content, meta.clone())?;
                    }
                    store
                        .set_session_tags(&session.id, &tags)?
                        .context("imported Session vanished")
                })
                .collect()
        })
    }

    pub(crate) fn imported_session_for_fingerprint(
        &self,
        fingerprint: &str,
    ) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT session_id FROM imported_session_bundles WHERE fingerprint=?1",
                params![fingerprint],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn remember_imported_session_fingerprint(
        &self,
        fingerprint: &str,
        session_id: &str,
    ) -> Result<()> {
        self.ex(
            "INSERT OR IGNORE INTO imported_session_bundles(fingerprint,session_id) VALUES(?1,?2)",
            params![fingerprint, session_id],
        )?;
        Ok(())
    }

    /// Fork a session: copy its messages (optionally only up to `up_to_seq`)
    /// and checkpoints into a new independent session.
    pub fn fork_session(
        &self,
        id: &str,
        name: Option<String>,
        up_to_seq: Option<i64>,
    ) -> Result<Option<SessionInfo>> {
        self.ensure_topic_chat_writable(id)?;
        self.transaction(|st| st.fork_session_locked(id, name, up_to_seq))
    }

    fn fork_session_locked(
        &self,
        id: &str,
        name: Option<String>,
        up_to_seq: Option<i64>,
    ) -> Result<Option<SessionInfo>> {
        let Some(orig) = self.get_session(id)? else {
            return Ok(None);
        };
        if self.session_deleted(id)? {
            return Ok(None);
        }
        // Decode only the requested prefix, inside this same transaction.
        // Conversion errors in excluded later rows no longer abort a bounded
        // fork; included rows still use the ordinary row_msg contract.
        let messages = match up_to_seq {
            Some(limit) => self.list_messages_up_to(id, limit)?,
            None => self.list_messages(id)?,
        };
        let point = messages.last().map(|message| message.seq).unwrap_or(0);
        let checkpoints: Vec<(String, String, i64)> = self.ps(
            "SELECT id,summary,up_to_seq FROM checkpoints WHERE session_id=?1 AND up_to_seq<=?2 ORDER BY up_to_seq,rowid"
        )?.query_map(params![id,point], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let name = name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("{} (fork)", orig.name));
        let fork = self.create_session(Some(name))?;
        self.set_session_model(&fork.id, orig.model, orig.reasoning_effort)?;
        for message in messages {
            self.ex("INSERT INTO messages(id,session_id,seq,role,content,created_at,meta,generated_by) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)", params![uuid::Uuid::new_v4().to_string(),fork.id,message.seq,message.role,message.content,message.created_at,message.meta,message.generated_by])?;
            self.add_unicode_search_index(self.conn.last_insert_rowid(), &message.content)?;
        }
        let complete = up_to_seq.is_none()
            || !self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=?1 AND seq>?2)",
                params![id, point],
                |r| r.get::<_, bool>(0),
            )?;
        self.copy_plan_at(id, &fork.id, point, complete)?;
        for (source_id, summary, up_to) in checkpoints {
            let copied_id = self.save_checkpoint(&fork.id, &summary, up_to)?;
            // The summary's evidence can outlive the original message rows.
            // Rebind it to this independent checkpoint ID, not the parent's
            // session/run key, and never pull evidence from a later cut.
            for origin in self.data_origins(id, &format!("checkpoint:{source_id}"))? {
                self.record_data_origin(&fork.id, &format!("checkpoint:{copied_id}"), &origin)?;
            }
        }
        self.ex(
            "UPDATE sessions SET forked_from=?2,fork_point_seq=?3,updated_at=?4 WHERE id=?1",
            params![fork.id, id, point, now()],
        )?;
        // The fork works in the same directory, to the same instructions.
        if orig.instructions.is_some() {
            self.set_session_instructions(&fork.id, orig.instructions.as_deref())?;
        }
        match orig.cwd.as_deref() {
            Some(cwd) => self.set_session_cwd(&fork.id, Some(cwd)),
            None => self.get_session(&fork.id),
        }
    }

    /// English word-prefix and Unicode substring search across session messages.
    pub fn search_sessions(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        Ok(self.search_sessions_with_scope(query, limit)?.hits)
    }

    pub(crate) fn optimize_message_search_step(
        &self,
        index: MessageSearchIndex,
        start: bool,
    ) -> Result<bool> {
        const MERGE_PAGES: i64 = 64;
        let (merge, optimize) = match index {
            MessageSearchIndex::Words => (
                "INSERT INTO messages_fts(messages_fts,rank) VALUES('merge',?1)",
                "INSERT INTO messages_fts(messages_fts) VALUES('optimize')",
            ),
            MessageSearchIndex::Unicode => (
                "INSERT INTO messages_unicode_fts(messages_unicode_fts,rank) VALUES('merge',?1)",
                "INSERT INTO messages_unicode_fts(messages_unicode_fts) VALUES('optimize')",
            ),
        };
        let before = self.conn.total_changes();
        self.conn
            .execute(merge, [if start { -MERGE_PAGES } else { MERGE_PAGES }])?;
        let changed = self.conn.total_changes() - before >= 2;
        if start && !changed {
            // A negative merge found nothing to optimize, so the full FTS
            // command can finish without holding the writer for a merge.
            self.conn.execute(optimize, [])?;
        }
        Ok(changed)
    }

    pub fn search_sessions_with_scope(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<formless_protocol::SearchResults> {
        let query = query.trim();
        let comparisons = query.strip_prefix("in:comparisons ");
        let query = comparisons.unwrap_or(query).trim();
        if query.is_empty() {
            return Ok(formless_protocol::SearchResults {
                hits: Vec::new(),
                searched_latest: None,
            });
        }
        let limit = limit.clamp(1, 200);
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        let mut literal = None;
        let (sql, verify_terms) = if query.is_ascii() {
            let fts = fts_query(query);
            let phrase = fts.as_ref().and_then(|_| identifier_prefix_phrase(query));
            if let Some(fts) = fts {
                if let Some(phrase) = phrase {
                    args.push(fts.into());
                    args.push((limit as i64).into());
                    args.push(phrase.into());
                    (
                        "SELECT m.session_id, s.name, m.id, m.seq, m.role, m.rowid, m.created_at \
                         FROM messages_fts f JOIN messages m ON m.rowid = f.rowid \
                         JOIN search_sessions s ON s.id = m.session_id AND s.deleted_at IS NULL \
                         WHERE messages_fts MATCH ?1 \
                         ORDER BY CASE WHEN m.rowid IN \
                           (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?3) \
                           THEN 0 ELSE 1 END, bm25(messages_fts), m.created_at DESC, m.rowid DESC LIMIT ?2"
                            .to_owned(),
                        None,
                    )
                } else {
                    args.push(fts.into());
                    args.push((limit as i64).into());
                    (
                        "SELECT m.session_id, s.name, m.id, m.seq, m.role, m.rowid, m.created_at \
                         FROM messages_fts f JOIN messages m ON m.rowid = f.rowid \
                         JOIN search_sessions s ON s.id = m.session_id AND s.deleted_at IS NULL \
                         WHERE messages_fts MATCH ?1 \
                         ORDER BY bm25(messages_fts), m.created_at DESC, m.rowid DESC LIMIT ?2"
                            .to_owned(),
                        None,
                    )
                }
            } else {
                literal = Some(query.to_owned());
                args.push((SEARCH_RECENT_MESSAGES as i64).into());
                (RECENT_SEARCH_SQL.to_owned(), None)
            }
        } else {
            let normalized_query = search_normalize(query);
            let normalized_terms: Vec<String> =
                search_words(&normalized_query).map(str::to_owned).collect();
            let ascii_terms: Vec<String> = normalized_terms
                .iter()
                .filter(|term| term.is_ascii())
                .cloned()
                .collect();
            let unicode_terms: Vec<UnicodeSearchTerm> = normalized_terms
                .into_iter()
                .filter(|term| !term.is_ascii())
                .map(|normalized| UnicodeSearchTerm {
                    latin_folded: latin_folded_term(&normalized),
                    normalized,
                })
                .collect();
            let unicode_candidates = unicode_terms
                .iter()
                .filter_map(|term| {
                    Some((
                        unicode_search_query(std::slice::from_ref(term))?,
                        fts_query(&term.normalized)?,
                    ))
                })
                .collect::<Vec<_>>();
            let ascii_fts = fts_query(&ascii_terms.join(" "));
            let unicode_phrase = identifier_prefix_phrase(&normalized_query);
            if !unicode_candidates.is_empty() {
                let mut conditions = Vec::new();
                for (index_query, legacy_fts) in unicode_candidates {
                    args.push(index_query.into());
                    let index_position = args.len();
                    args.push(legacy_fts.into());
                    let legacy_position = args.len();
                    conditions.push(format!(
                        "(m.rowid IN (SELECT rowid FROM messages_unicode_fts WHERE messages_unicode_fts MATCH ?{index_position}) \
                         OR m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?{legacy_position}))"
                    ));
                }
                if let Some(ascii_fts) = ascii_fts {
                    args.push(ascii_fts.into());
                    conditions.push(format!(
                        "m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?{})",
                        args.len()
                    ));
                }
                let sql = format!(
                    "SELECT m.session_id, s.name, m.id, m.seq, m.role, m.rowid, m.created_at \
                     FROM messages m JOIN search_sessions s ON s.id=m.session_id AND s.deleted_at IS NULL \
                     WHERE {}",
                    conditions.join(" AND ")
                );
                let order = if let Some(phrase) = unicode_phrase {
                    args.push(phrase.into());
                    format!(
                        "CASE WHEN m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?{}) THEN 0 ELSE 1 END, m.created_at DESC, m.rowid DESC",
                        args.len()
                    )
                } else {
                    "m.created_at DESC, m.rowid DESC".to_owned()
                };
                (format!("{sql} ORDER BY {order}"), Some(unicode_terms))
            } else if let Some(ascii_fts) = ascii_fts {
                args.push(ascii_fts.into());
                args.push((limit as i64).into());
                (
                    "SELECT m.session_id, s.name, m.id, m.seq, m.role, m.rowid, m.created_at \
                     FROM messages_fts f JOIN messages m ON m.rowid=f.rowid \
                     JOIN search_sessions s ON s.id=m.session_id AND s.deleted_at IS NULL \
                     WHERE messages_fts MATCH ?1 \
                     ORDER BY bm25(messages_fts), m.created_at DESC, m.rowid DESC LIMIT ?2"
                        .to_owned(),
                    None,
                )
            } else {
                literal = Some(normalized_query);
                args.push((SEARCH_RECENT_MESSAGES as i64).into());
                (RECENT_SEARCH_SQL.to_owned(), None)
            }
        };
        // Apply the scope before ranking or limiting FTS and fallback results.
        let sql = format!(
            "WITH search_sessions AS (SELECT id,name,deleted_at FROM sessions s
             WHERE (s.forked_from IS NOT NULL AND EXISTS
                 (SELECT 1 FROM json_each(s.tags) WHERE value GLOB 'comparison:cmp1:*')) = {})
             {sql}",
            i32::from(comparisons.is_some())
        );
        let mut stmt = self.ps(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
        let needle = search_words(query).next().unwrap_or(query).to_lowercase();
        let mut terms = HashMap::new();
        for word in search_words(query) {
            let next = terms.len();
            terms
                .entry(crate::fuzzy::fold_chars(word).collect())
                .or_insert(next);
        }
        let needle: Vec<_> = crate::fuzzy::fold_chars(&needle).collect();
        let literal_needle: Option<Vec<_>> = literal
            .as_ref()
            .map(|text| text.chars().map(|ch| ch.to_ascii_lowercase()).collect());
        let encoding: String = self
            .ps("PRAGMA encoding")?
            .query_row([], |row| row.get(0))?;
        let encoding = match encoding.as_str() {
            "UTF-16le" => SearchEncoding::Utf16Le,
            "UTF-16be" => SearchEncoding::Utf16Be,
            _ => SearchEncoding::Utf8,
        };
        let mut hits = Vec::new();
        while let Some(row) = rows.next()? {
            let content = SearchContent(
                self.conn.blob_open(
                    rusqlite::DatabaseName::Main,
                    "messages",
                    "content",
                    row.get(5)?,
                    true,
                )?,
                encoding,
            );
            if let Some(terms) = &verify_terms {
                if !session_search_matches(&content, terms)? {
                    continue;
                }
            }
            if let Some(needle) = &literal_needle {
                if !content.scan(|chars| {
                    matching_range(
                        chars.map(|ch| ch.to_ascii_lowercase()).enumerate(),
                        needle,
                        false,
                    )
                    .is_some()
                })? {
                    continue;
                }
            }
            hits.push(SearchHit {
                session_id: row.get(0)?,
                session_name: row.get(1)?,
                message_id: row.get(2)?,
                seq: row.get(3)?,
                role: row.get(4)?,
                snippet: if terms.len() > 1 {
                    multi_term_snippet(&content, &terms)?
                } else {
                    make_snippet(&content, &needle)?
                },
                created_at: row.get(6)?,
            });
            if hits.len() >= limit {
                break;
            }
        }
        Ok(formless_protocol::SearchResults {
            hits,
            searched_latest: literal.map(|_| SEARCH_RECENT_MESSAGES),
        })
    }

    /// Rewrite one explicitly requested retry. Admission wraps this in its
    /// transaction so a later failure also rolls back the fork and feedback.
    pub(crate) fn prepare_retry(
        &self,
        session_id: &str,
        keep_original: bool,
    ) -> Result<Option<SessionInfo>> {
        self.transaction(|st| {
            anyhow::ensure!(!st.session_deleted(session_id)?, "Session not found");
            let (id, seq, content) = st.last_user_message(session_id)?.context("nothing to retry")?;
            anyhow::ensure!(
                !Self::is_steer_message(&st.get_message(session_id, &id)?.context("user message not found")?),
                "The last user message is a mid-Run steer, not a task. Send the full task as a new message instead."
            );
            let has_answer: bool = st.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=?1 AND seq>?2
                   AND role IN ('assistant','tool'))",
                params![session_id, seq],
                |row| row.get(0),
            )?;
            let original = if keep_original && has_answer {
                let source = st.get_session(session_id)?.context("Session not found")?;
                // Put the fork identifier first so even a truncated Session
                // list distinguishes retries. Never use message text as a title.
                let prefix = |id: &str| format!("Original {:.8} · ", id);
                let stem = if source.forked_from.is_some() {
                    source.name.strip_prefix(&prefix(&source.id)).unwrap_or(&source.name)
                        .trim_end_matches(" · original answer")
                } else {
                    &source.name
                };
                let fork = st.fork_session(session_id, None, None)?.context("Session not found")?;
                let name = format!("{}{stem}", prefix(&fork.id));
                Some(st.rename_session(&fork.id, &name)?.context("retry fork disappeared")?)
            } else {
                None
            };
            if has_answer {
                st.mark_followup_after(session_id, "edited", Some(seq))?;
            }
            st.edit_message(session_id, &id, &content)?.context("user message not found")?;
            Ok(original)
        })
    }

    /// Edit a user message in place and delete everything after it
    /// (later messages and checkpoints that covered them), for edit-and-retry.
    /// Returns the edited message, or `None` if not found / not a user message.
    pub fn edit_message(
        &self,
        session_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<Option<MessageInfo>> {
        self.ensure_topic_chat_writable(session_id)?;
        let found = self.get_message(session_id, message_id)?;
        let Some(mut msg) = found else {
            return Ok(None);
        };
        if msg.role != "user" {
            return Ok(None);
        }
        let replacement_meta = if msg.content.as_str() != content {
            msg.meta.as_deref().and_then(|metadata| {
                let mut meta = serde_json::from_str::<Value>(metadata).ok()?;
                let removed = meta.as_object_mut()?.remove("steer").is_some();
                removed.then(|| meta.to_string())
            })
        } else {
            None
        };
        let meta_changed = replacement_meta.is_some();
        if let Some(metadata) = replacement_meta {
            msg.meta = Some(metadata);
        }
        self.note_rewrite();
        // One edit is one commit: four separate ones cost four fsyncs (or
        // four WAL commits) for a single user action.
        self.transaction(|st| {
            let tx = &st.conn;
            let (rowid, previous_content): (i64, String) = tx.query_row(
                "SELECT rowid,content FROM messages WHERE session_id=?1 AND id=?2",
                params![session_id, message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            st.remove_unicode_search_index(rowid, &previous_content)?;
            if meta_changed {
                tx.execute(
                    "UPDATE messages SET content=?3, meta=?4 WHERE session_id=?1 AND id=?2",
                    params![session_id, message_id, content, msg.meta.as_deref()],
                )?;
            } else {
                tx.execute(
                    "UPDATE messages SET content=?3 WHERE session_id=?1 AND id=?2",
                    params![session_id, message_id, content],
                )?;
            }
            st.add_unicode_search_index(rowid, content)?;
            {
                let mut statement = tx
                    .prepare("SELECT rowid,content FROM messages WHERE session_id=?1 AND seq>?2")?;
                let mut rows = statement.query(params![session_id, msg.seq])?;
                while let Some(row) = rows.next()? {
                    let rowid: i64 = row.get(0)?;
                    match row.get::<_, String>(1) {
                        Ok(content) => st.remove_unicode_search_index(rowid, &content)?,
                        Err(rusqlite::Error::InvalidColumnType(_, _, _)) => {
                            st.remove_unicode_search_index_by_rowid(rowid)?;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            tx.execute(
                "DELETE FROM messages WHERE session_id=?1 AND seq>?2",
                params![session_id, msg.seq],
            )?;
            tx.execute(
                "DELETE FROM checkpoints WHERE session_id=?1 AND up_to_seq>=?2",
                params![session_id, msg.seq],
            )?;
            tx.execute(
                "UPDATE sessions SET updated_at=?2 WHERE id=?1",
                params![session_id, now()],
            )?;
            st.truncate_plan_revisions(session_id, msg.seq)?;
            msg.content = content.to_string();
            Ok(Some(msg))
        })
    }

    pub fn create_run(&self, session_id: &str) -> Result<String> {
        self.transaction(|st|{
        let topic:bool=st.conn.query_row("SELECT EXISTS(SELECT 1 FROM topics WHERE topic_session_id=?1)",[session_id],|row|row.get(0))?;
        if topic {st.abandon_resumable_runs(session_id)?;}
        let id = uuid::Uuid::new_v4().to_string();
        let t = now();
        st.ex(
            "INSERT INTO runs(id,session_id,status,created_at,updated_at,start_message_id,start_message_seq) VALUES(?1,?2,'running',?3,?3,(SELECT id FROM messages WHERE session_id=?2 ORDER BY seq DESC,rowid DESC LIMIT 1),(SELECT COALESCE(MAX(seq),0) FROM messages WHERE session_id=?2))",
            params![id, session_id, t],
        )?;
        Ok(id)
        })
    }
    pub(crate) fn abandon_resumable_runs(&self, session: &str) -> Result<usize> {
        Ok(self.conn.execute("UPDATE runs SET status='abandoned',updated_at=?2 WHERE session_id=?1 AND status IN ('paused','interrupted')",params![session,now()])?)
    }
    pub(crate) fn pause_run_for_storage_full(
        &self,
        run_id: &str,
        reason: &str,
        terminal_pause: bool,
    ) -> Result<()> {
        let status: Option<String> = self
            .conn
            .query_row(
                "SELECT status FROM runs WHERE id=?1",
                params![run_id],
                |row| row.get(0),
            )
            .optional()?;
        if matches!(status.as_deref(), Some("running" | "paused"))
            || (terminal_pause && status.as_deref() == Some("completed"))
        {
            self.set_run_error(run_id, reason)?;
            self.set_run_status(run_id, "paused")?;
        }
        Ok(())
    }
    /// Only inspect the original Runs on tagged forks, not copied prompts.
    /// A crash can leave a terminal Run without its comparison snapshot. Rebuild
    /// that snapshot using the Run's own message boundaries and no model calls.
    pub(crate) fn recover_comparison_notices(&self) -> Result<BTreeMap<String, (String, bool)>> {
        let mut stmt = self.ps(
            "SELECT json_extract(m.meta,'$.comparison.comparison_id'), s.forked_from, r.id,
                    json_extract(m.meta,'$.comparison.result') IS NULL,
                    COALESCE(json_extract(m.meta,'$.comparison.notice_ack'),0)
             FROM sessions s CROSS JOIN runs r ON r.session_id=s.id
             CROSS JOIN messages m ON m.id=r.start_message_id AND m.session_id=s.id
             WHERE s.forked_from IS NOT NULL AND s.deleted_at IS NULL
               AND instr(s.tags,'comparison:cmp1:')>0 AND json_valid(m.meta)
               AND json_extract(m.meta,'$.comparison.run_id')=r.id
               AND json_extract(m.meta,'$.comparison.notice_pending')=1",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut pending = BTreeMap::new();
        for (group, origin, run, missing, ack_required) in rows {
            if missing {
                let Some(receipt) = self.comparison_fork(&run)? else {
                    continue;
                };
                let Some(metric) = self.run_metric(&run)? else {
                    continue;
                };
                let Some(model) = receipt["forks"]
                    .as_array()
                    .and_then(|forks| forks.iter().find(|f| f["run_id"] == run))
                    .and_then(|f| f["model"].as_str())
                else {
                    continue;
                };
                // Only a finalized boundary can attribute an answer. An
                // interrupted Run must never borrow a later turn's response.
                let answer = self.ps(
                    "SELECT a.id, a.meta FROM runs r JOIN messages a ON a.session_id=r.session_id
                     WHERE r.id=?1 AND a.seq>r.start_message_seq AND a.seq<=r.end_message_seq
                       AND a.role='assistant' AND a.content<>''
                     ORDER BY a.seq DESC LIMIT 1"
                )?.query_row([&run], |row| Ok((row.get::<_,String>(0)?,row.get::<_,Option<String>>(1)?))).optional()?;
                let served_model = answer
                    .as_ref()
                    .and_then(|(_, meta)| serde_json::from_str::<Value>(meta.as_deref()?).ok())
                    .and_then(|meta| serde_json::from_value(meta["model"].clone()).ok());
                self.record_comparison_result(
                    &run,
                    &formless_protocol::ComparisonResult {
                        model: model.to_owned(),
                        session_id: metric.session_id,
                        status: metric.status,
                        served_model,
                        answer: String::new(),
                        duration_ms: metric.duration_ms,
                        tokens: metric.prompt_tokens + metric.completion_tokens,
                        steps: metric.steps,
                        // Do not re-price historical usage with today's configuration.
                        cost: None,
                    },
                    answer.as_ref().map(|(id, _)| id.as_str()),
                )?;
            }
            if !pending.contains_key(&group) {
                if let Some(target) = self.comparison_notice_target(&origin, &group)? {
                    pending.insert(group, (target, ack_required));
                }
            }
        }
        Ok(pending)
    }

    /// An origin can disappear while its comparisons are still running. Elect
    /// the first visible surviving member in the original model order instead.
    pub(crate) fn comparison_notice_target(
        &self,
        origin: &str,
        group: &str,
    ) -> Result<Option<String>> {
        if self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND deleted_at IS NULL)",
            [origin],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(Some(origin.to_owned()));
        }
        for run in group.trim_start_matches("cmp1:").split('.').take(4) {
            let target = self
                .ps(
                    "SELECT s.id FROM runs r JOIN sessions s ON r.session_id=s.id
                 JOIN messages m ON m.id=r.start_message_id AND m.session_id=s.id
                 WHERE r.id=?1 AND s.deleted_at IS NULL AND json_valid(m.meta)
                   AND json_extract(m.meta,'$.comparison.comparison_id')=?2",
                )?
                .query_row(params![run, group], |r| r.get::<_, String>(0))
                .optional()?;
            if target.is_some() {
                return Ok(target);
            }
        }
        Ok(None)
    }

    /// Preserve the normal busy timeout on the first ACK. Later attempts
    /// must not multiply that timeout while holding the shared writer.
    pub(crate) fn acknowledge_comparison_notice(&self, group: &str, retry: bool) -> Result<()> {
        let _timeout = retry
            .then(|| ScopedBusyTimeout::nonblocking(&self.conn))
            .transpose()?;
        self.dispatch_comparison_notice(group, || true)?;
        Ok(())
    }

    /// Clear every original receipt atomically. For acknowledged delivery,
    /// call only after the owning client reports presentation. Legacy callers
    /// roll back the provisional claim if no queue accepts the notice.
    /// True means this or an earlier dispatch consumed the group notice.
    pub(crate) fn dispatch_comparison_notice(
        &self,
        group: &str,
        enqueue: impl FnOnce() -> bool,
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let mut claimed = false;
        for run in group.trim_start_matches("cmp1:").split('.').take(4) {
            claimed |= self.ex(
                "UPDATE messages SET meta=json_remove(meta,'$.comparison.notice_pending')
                     WHERE id=(SELECT start_message_id FROM runs WHERE id=?1)
                       AND json_extract(meta,'$.comparison.run_id')=?1
                       AND json_extract(meta,'$.comparison.comparison_id')=?2
                       AND json_extract(meta,'$.comparison.notice_pending')=1",
                params![run, group],
            )? > 0;
        }
        if claimed && !enqueue() {
            tx.rollback()?;
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    /// The opaque group ID contains the original ordered Run keys. It remains
    /// usable after any subset of forks is removed without an orphaned index.
    pub(crate) fn comparison_group(&self, id: &str) -> Result<Option<Value>> {
        let Some(keys) = id.strip_prefix("cmp1:") else {
            return Ok(None);
        };
        if keys.len() > 4 * 36 + 3 {
            return Ok(None);
        }
        let runs: Vec<_> = keys.split('.').collect();
        if !(2..=4).contains(&runs.len())
            || runs
                .iter()
                .any(|key| key.len() != 36 || uuid::Uuid::parse_str(key).is_err())
        {
            return Ok(None);
        }
        self.read_transaction(|st| {
            // Reserve room for the JSON envelope and tolerate worst-case string
            // escaping before loading a group's answer bodies into memory.
            let mut remaining = (formless_protocol::MAX_FRAME_BYTES - 4096) / 6;
            let mut receipts = Vec::with_capacity(runs.len());
            for run in &runs {
                let raw: Option<i64> = st.ps(
                    "SELECT COALESCE(length(CAST(m.meta AS BLOB)),0)+COALESCE(length(CAST(a.content AS BLOB)),0)
                     FROM runs r JOIN sessions s ON s.id=r.session_id AND s.deleted_at IS NULL
                     JOIN messages m ON m.id=r.start_message_id AND m.session_id=r.session_id
                     LEFT JOIN messages a ON a.id=json_extract(m.meta,'$.comparison.answer_message_id')
                        AND a.session_id=r.session_id AND a.role='assistant'
                     WHERE r.id=?1 AND json_valid(m.meta) AND json_extract(m.meta,'$.comparison.comparison_id')=?2",
                )?.query_row(params![run,id], |row|row.get(0)).optional()?;
                let Some(raw) = raw else {
                    receipts.push(None);
                    continue;
                };
                remaining = remaining.checked_sub(usize::try_from(raw)?)
                    .context("comparison exceeds the group reply size limit; use sessions comparison-result for individual Runs")?;
                receipts.push(st.comparison_fork(run)?);
            }
            let Some(survivor) = receipts.iter().flatten().next() else {
                return Ok(None);
            };
            let origin = survivor["origin"].clone();
            let mut members = survivor["forks"]
                .as_array()
                .context("missing comparison members")?
                .clone();
            anyhow::ensure!(
                members
                    .iter()
                    .map(|f| f["run_id"].as_str())
                    .eq(runs.iter().map(|r| Some(*r))),
                "inconsistent comparison membership"
            );
            for (member, receipt) in members.iter_mut().zip(receipts) {
                if let Some(mut receipt) = receipt {
                    member["run_status"] = receipt["run_status"].take();
                    member["result"] = receipt["result"].take();
                } else {
                    member["run_status"] = json!("unavailable");
                    member["result"] = Value::Null;
                }
            }
            Ok(Some(
                json!({"comparison_id":id,"origin":origin,"forks":members}),
            ))
        })
    }

    /// A fork owns its receipt through the exact prompt its Run started from.
    /// Copies of the prompt in subsequent forks cannot become the Run's receipt.
    pub(crate) fn comparison_fork(&self, run_id: &str) -> Result<Option<Value>> {
        let row = self
            .ps("SELECT r.status, json_extract(m.meta, '$.comparison')
             FROM runs r JOIN messages m ON m.id=r.start_message_id AND m.session_id=r.session_id
             JOIN sessions s ON s.id=r.session_id AND s.deleted_at IS NULL
             WHERE r.id=?1 AND json_valid(m.meta)")?
            .query_row([run_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .optional()?;
        let Some((status, Some(receipt))) = row else {
            return Ok(None);
        };
        let mut receipt: Value = serde_json::from_str(&receipt)?;
        if receipt["run_id"].as_str() != Some(run_id) {
            return Ok(None);
        }
        if receipt["result"].is_object() {
            // The report owns metrics, while the transcript owns answer text. Editing
            // or deleting the answer must not leave an extra copy in the prompt.
            let answer = match receipt["answer_message_id"].as_str() {
                Some(id) => self
                    .ps(
                        "SELECT m.content FROM messages m JOIN runs r ON r.session_id=m.session_id
                                     WHERE r.id=?1 AND m.id=?2 AND m.role='assistant'",
                    )?
                    .query_row(params![run_id, id], |r| r.get::<_, String>(0))
                    .optional()?,
                None => Some(String::new()),
            };
            receipt["result"]["answer"] = json!(answer);
        }
        if let Some(fields) = receipt.as_object_mut() {
            fields.remove("notice_pending");
            fields.remove("notice_ack");
        }
        receipt["run_status"] = json!(status);
        Ok(Some(receipt))
    }

    pub(crate) fn record_comparison_prompt(
        &self,
        message: &mut MessageInfo,
        receipt: &Value,
    ) -> Result<()> {
        let metadata: String = self
            .ps(
                "UPDATE messages SET meta=json_set(COALESCE(meta,'{}'),'$.comparison',json(?2))
             WHERE id=?1 RETURNING meta",
            )?
            .query_row(params![message.id, receipt.to_string()], |r| r.get(0))?;
        message.meta = Some(metadata);
        Ok(())
    }

    pub(crate) fn record_comparison_result(
        &self,
        run_id: &str,
        result: &formless_protocol::ComparisonResult,
        answer_id: Option<&str>,
    ) -> Result<()> {
        let mut summary = serde_json::to_value(result)?;
        summary
            .as_object_mut()
            .context("comparison result is not an object")?
            .remove("answer");
        let changed = self.ex(
            "UPDATE messages SET meta=json_set(meta,'$.comparison.result',json(?2),'$.comparison.answer_message_id',?3)
             WHERE id=(SELECT start_message_id FROM runs WHERE id=?1)
             AND json_extract(meta,'$.comparison.run_id')=?1
             AND json_extract(meta,'$.comparison.result') IS NULL",
            params![run_id, summary.to_string(), answer_id],
        )?;
        // An already saved result or a removed fork is an idempotent retry.
        if changed == 0 {
            if let Some(receipt) = self.comparison_fork(run_id)? {
                anyhow::ensure!(
                    !receipt["result"].is_null(),
                    "comparison result not persisted"
                );
            }
        }
        Ok(())
    }

    pub fn run_status(&self, run_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT status FROM runs WHERE id=?1",
                params![run_id],
                |r| r.get::<_, String>(0),
            )
            .ok())
    }
    pub(crate) fn run_usd_parent(&self, run_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT run_usd_parent_id FROM runs WHERE id=?1",
                params![run_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }
    pub(crate) fn set_run_usd_parent(&self, run_id: &str, parent: &str) -> Result<()> {
        if run_id == parent {
            return Err(anyhow!("a Run cannot carry its own prior spend"));
        }
        let changed = self.conn.execute(
            "UPDATE runs SET run_usd_parent_id=?2 WHERE id=?1 AND session_id=(SELECT session_id FROM runs WHERE id=?2)",
            params![run_id, parent],
        )?;
        if changed != 1 {
            return Err(anyhow!("could not associate resumed Run with prior spend"));
        }
        Ok(())
    }

    pub(crate) fn running_run_ids(&self) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM runs WHERE status='running'")?;
        let ids = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }
    /// Record a built-in call: outcome and a short kind, never its input
    /// or output.
    pub fn record_builtin_call(
        &self,
        name: &str,
        session_id: &str,
        run_id: &str,
        ok: bool,
        kind: &str,
        duration_ms: i64,
    ) -> Result<()> {
        self.ex(
            "INSERT INTO builtin_calls(name,session_id,run_id,ok,kind,duration_ms,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![name, session_id, run_id, ok, kind, duration_ms, now()],
        )?;
        Ok(())
    }

    /// Whether this Run already had a `find_tools` call that found nothing.
    pub fn run_had_empty_find(&self, run_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM builtin_calls WHERE run_id=?1 AND name='find_tools' AND kind='empty')",
            params![run_id],
            |r| r.get(0),
        )?)
    }

    /// Per built-in: calls, failures, and counts per kind.
    pub fn builtin_stats(
        &self,
        since: Option<&str>,
    ) -> Result<Vec<formless_protocol::BuiltinStatInfo>> {
        let mut stmt = self.ps(
            "SELECT name, kind, COUNT(*), SUM(ok=0), AVG(duration_ms) FROM builtin_calls
             WHERE ?1 IS NULL OR created_at >= ?1 GROUP BY name, kind ORDER BY name, kind",
        )?;
        let mut out: Vec<formless_protocol::BuiltinStatInfo> = Vec::new();
        let rows = stmt.query_map(params![since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, f64>(4)?,
            ))
        })?;
        for row in rows {
            let (name, kind, calls, failures, avg_ms) = row?;
            let s = match out.last_mut() {
                Some(s) if s.name == name => s,
                _ => {
                    out.push(formless_protocol::BuiltinStatInfo {
                        name: name.clone(),
                        ..Default::default()
                    });
                    out.last_mut().expect("just pushed")
                }
            };
            s.total_ms += avg_ms * calls as f64;
            s.calls += calls;
            s.failures += failures;
            if !kind.is_empty() {
                s.kinds.insert(kind, calls);
            }
        }
        for s in &mut out {
            s.avg_ms = if s.calls > 0 {
                s.total_ms / s.calls as f64
            } else {
                0.0
            };
        }
        Ok(out)
    }

    /// Split a step's tokens evenly over the tool calls it made: each
    /// top-level Invocation the Run started since `since` gets one share
    /// (built-in calls absorb theirs).
    pub fn attribute_step_tokens(
        &self,
        run_id: &str,
        since: &str,
        tokens: i64,
        calls: usize,
    ) -> Result<()> {
        if tokens <= 0 || calls == 0 {
            return Ok(());
        }
        let share = tokens / calls as i64;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE invocations SET tokens=tokens+?3 WHERE run_id=?1 AND parent_id IS NULL AND created_at>=?2",
            params![run_id, since, share],
        )?;
        // A run_script call's share is split over the Tools it called.
        tx.execute(
            "UPDATE invocations SET tokens=tokens+?3/(SELECT count(*) FROM invocations s WHERE s.parent_id=invocations.parent_id) \
             WHERE run_id=?1 AND parent_id LIKE 'script:%' AND created_at>=?2",
            params![run_id, since, share],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record one finished `run_script` (SPEC §7.12).
    #[allow(clippy::too_many_arguments)]
    pub fn record_script(
        &self,
        id: &str,
        session_id: &str,
        run_id: &str,
        hash: &str,
        source: &str,
        uses: &[String],
        status: &str,
        error: &str,
        duration_ms: i64,
        saved_tool: &str,
    ) -> Result<()> {
        let changed = self.ex(
            "INSERT INTO scripts(id,session_id,run_id,hash,source,uses,status,error,duration_ms,saved_tool,created_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(id) DO UPDATE SET status=excluded.status,error=excluded.error,duration_ms=excluded.duration_ms,saved_tool=excluded.saved_tool
             WHERE scripts.session_id IS excluded.session_id AND scripts.run_id IS excluded.run_id
             AND scripts.hash=excluded.hash AND scripts.source=excluded.source AND scripts.uses=excluded.uses
             AND scripts.status='running' AND excluded.status<>'running'",
            params![
                id,
                session_id,
                run_id,
                hash,
                source,
                serde_json::to_string(uses)?,
                status,
                error,
                duration_ms,
                saved_tool,
                now()
            ],
        )?;
        if changed != 1 {
            return Err(anyhow::anyhow!(
                "Script completion does not match its original execution identity"
            ));
        }
        Ok(())
    }

    /// Distinct Sessions that ran a script with this hash successfully.
    pub fn script_sessions(&self, hash: &str) -> Result<usize> {
        Ok(self.conn.query_row(
            "SELECT count(DISTINCT session_id) FROM scripts WHERE hash=?1 AND status='success'",
            params![hash],
            |r| r.get::<_, i64>(0),
        )? as usize)
    }

    /// Scripts run successfully in at least `threshold` Sessions and never
    /// saved as a Tool, most widespread first: (sessions, uses, latest source).
    pub fn recurring_scripts(
        &self,
        threshold: usize,
        limit: usize,
    ) -> Result<Vec<(usize, Vec<String>, String)>> {
        let mut stmt = self.ps("SELECT eligible.n, latest.uses, latest.source \
             FROM (SELECT hash, count(DISTINCT session_id) AS n \
                   FROM scripts WHERE status='success' GROUP BY hash \
                   HAVING n>=?1 AND max(saved_tool)='' ORDER BY n DESC LIMIT ?2) eligible \
             JOIN scripts latest ON latest.rowid=( \
                 SELECT rowid FROM scripts candidate WHERE candidate.hash=eligible.hash \
                 ORDER BY created_at DESC, rowid DESC LIMIT 1) \
             ORDER BY eligible.n DESC")?;
        let rows = stmt.query_map(params![threshold as i64, limit as i64], |r| {
            Ok((
                r.get::<_, i64>(0)? as usize,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (n, uses, source) = row?;
            out.push((n, serde_json::from_str(&uses).unwrap_or_default(), source));
        }
        Ok(out)
    }

    /// Tokens a Tool spent itself (`llm.complete` inside it).
    /// Charge an Invocation for its Tool's own model use (`llm`, `agent`):
    /// tokens, and USD when the model is priced.
    pub fn add_invocation_model_use(
        &self,
        inv_id: &str,
        tokens: i64,
        cost: Option<f64>,
    ) -> Result<()> {
        self.ex(
            "UPDATE invocations SET model_tokens=model_tokens+?2, model_cost=model_cost+COALESCE(?3,0), \
             model_unpriced=MAX(model_unpriced, ?3 IS NULL) WHERE id=?1",
            params![inv_id, tokens, cost],
        )?;
        Ok(())
    }

    pub fn add_invocation_served_model(
        &self,
        inv_id: &str,
        served_model: &formless_protocol::ServedModelInfo,
    ) -> Result<()> {
        use rusqlite::OptionalExtension;
        let stored = self
            .conn
            .query_row(
                "SELECT served_models FROM invocations WHERE id=?1",
                params![inv_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(stored) = stored else {
            return Ok(());
        };
        let mut models: Vec<formless_protocol::ServedModelInfo> =
            serde_json::from_str(&stored).unwrap_or_default();
        if !models.contains(served_model) {
            models.push(served_model.clone());
            self.ex(
                "UPDATE invocations SET served_models=?2 WHERE id=?1",
                params![inv_id, serde_json::to_string(&models)?],
            )?;
        }
        Ok(())
    }

    pub fn add_invocation_tokens(&self, inv_id: &str, tokens: i64) -> Result<()> {
        self.ex(
            "UPDATE invocations SET tokens=tokens+?2 WHERE id=?1",
            params![inv_id, tokens],
        )?;
        Ok(())
    }

    fn row_job(r: &rusqlite::Row) -> rusqlite::Result<formless_protocol::JobInfo> {
        Ok(formless_protocol::JobInfo {
            id: r.get("id")?,
            prompt: r.get("prompt")?,
            session_id: r.get("session_id")?,
            source_session_id: r.get("source_session_id")?,
            cron: r.get("cron")?,
            schedule_text: r.get("schedule_text")?,
            next_run: r.get("next_run")?,
            last_run: r.get("last_run")?,
            last_status: r.get("last_status")?,
            enabled: r.get::<_, i64>("enabled")? != 0,
            approved: r.get::<_, i64>("approved")? != 0,
            author: r.get("author")?,
            created_at: r.get("created_at")?,
            overlap: r.get("overlap")?,
            deliver: r
                .get::<_, Option<String>>("deliver")?
                .and_then(|d| serde_json::from_str(&d).ok()),
        })
    }

    /// A job's overlap policy and delivery target (SPEC §9.7).
    pub fn set_job_options(
        &self,
        id: &str,
        overlap: Option<&str>,
        deliver: Option<&serde_json::Value>,
    ) -> Result<()> {
        if let Some(targets) = deliver {
            crate::jobs::validate_delivery(targets)?;
        }
        if let Some(o) = overlap {
            self.ex("UPDATE jobs SET overlap=?2 WHERE id=?1", params![id, o])?;
        }
        if let Some(d) = deliver {
            // `{}` (or null) clears it.
            let empty = d.is_null() || d.as_object().is_some_and(|o| o.is_empty());
            let d = (!empty).then(|| d.to_string());
            self.ex("UPDATE jobs SET deliver=?2 WHERE id=?1", params![id, d])?;
        }
        Ok(())
    }

    pub fn set_job_source_session_id(&self, id: &str, source_session_id: &str) -> Result<()> {
        self.ex(
            "UPDATE jobs SET source_session_id=?2 WHERE id=?1",
            params![id, source_session_id],
        )?;
        Ok(())
    }

    /// Start a row of a job's history; returns its id.
    pub fn job_run_start(
        &self,
        job_id: &str,
        session_id: Option<&str>,
        trigger: &str,
        status: &str,
        detail: &str,
    ) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let finished = (status != "running").then(now);
        self.ex(
            "INSERT INTO job_runs(id,job_id,session_id,trigger,status,detail,started_at,finished_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![id, job_id, session_id, trigger, status, detail, now(), finished],
        )?;
        Ok(id)
    }

    pub fn job_run_finish(
        &self,
        id: &str,
        status: &str,
        detail: &str,
        cost: Option<f64>,
    ) -> Result<()> {
        self.ex(
            "UPDATE job_runs SET status=?2, detail=CASE WHEN ?3='' THEN detail ELSE ?3 END, cost=?4, finished_at=?5 WHERE id=?1",
            params![id, status, detail, cost, now()],
        )?;
        Ok(())
    }

    /// Delivery can finish after the Run. Preserve its duration and scheduling notes.
    pub(crate) fn append_job_delivery_detail(&self, id: &str, detail: &str) -> Result<()> {
        self.ex(
            "UPDATE job_runs SET detail=CASE WHEN detail='' THEN ?2 ELSE detail || '; ' || ?2 END WHERE id=?1",
            params![id, detail],
        )?;
        Ok(())
    }

    /// A job's latest runs, newest first.
    pub fn job_runs(
        &self,
        job_id: &str,
        limit: usize,
    ) -> Result<Vec<formless_protocol::JobRunInfo>> {
        let mut stmt = self.ps(
            "SELECT id, job_id, session_id, trigger, status, detail, cost, started_at, finished_at
             FROM job_runs WHERE job_id=?1 ORDER BY started_at DESC, rowid DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![job_id, limit as i64], |r| {
                Ok(formless_protocol::JobRunInfo {
                    id: r.get(0)?,
                    job_id: r.get(1)?,
                    session_id: r.get(2)?,
                    trigger: r.get(3)?,
                    status: r.get(4)?,
                    detail: crate::jobs::receipt_detail(r.get(5)?, false),
                    cost: r.get(6)?,
                    started_at: r.get(7)?,
                    finished_at: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// How many messages wait in a Session's queue.
    pub fn queued_count(&self, session_id: &str) -> Result<usize> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM queued_messages WHERE session_id=?1",
            params![session_id],
            |r| r.get::<_, i64>(0),
        )? as usize)
    }

    pub fn create_job(
        &self,
        prompt: &str,
        session_id: Option<&str>,
        cron: Option<&str>,
        next_run: &str,
        approved: bool,
        author: &str,
    ) -> Result<formless_protocol::JobInfo> {
        self.create_job_with_schedule(prompt, session_id, cron, next_run, approved, author, cron)
    }

    pub fn create_job_with_schedule(
        &self,
        prompt: &str,
        session_id: Option<&str>,
        cron: Option<&str>,
        next_run: &str,
        approved: bool,
        author: &str,
        schedule_text: Option<&str>,
    ) -> Result<formless_protocol::JobInfo> {
        let created = now();
        let id = insert_short_id('j', "job", uuid::Uuid::new_v4, |id| {
            self.ex(
                "INSERT INTO jobs(id,prompt,session_id,cron,schedule_text,next_run,enabled,approved,author,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?7,?8,?9)
                 ON CONFLICT(id) DO NOTHING",
                params![
                    id,
                    prompt,
                    session_id,
                    cron,
                    schedule_text.or(cron),
                    next_run,
                    approved,
                    author,
                    created
                ],
            )
        })?;
        self.get_job(&id)?.context("job vanished")
    }

    pub fn update_job_schedule(
        &self,
        id: &str,
        schedule_text: &str,
        cron: &str,
        next_run: &str,
    ) -> Result<bool> {
        Ok(self.ex(
            "UPDATE jobs SET schedule_text=?2,cron=?3,next_run=?4 WHERE id=?1 AND cron IS NOT NULL",
            params![id, schedule_text, cron, next_run],
        )? > 0)
    }

    pub fn get_job(&self, id: &str) -> Result<Option<formless_protocol::JobInfo>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM jobs WHERE id=?1", params![id], Self::row_job)
            .ok())
    }

    pub fn list_jobs(&self) -> Result<Vec<formless_protocol::JobInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM jobs ORDER BY created_at, rowid")?;
        let rows = stmt
            .query_map([], Self::row_job)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Enabled, approved jobs whose time has come.
    pub fn due_jobs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<formless_protocol::JobInfo>> {
        Ok(self
            .list_jobs()?
            .into_iter()
            .filter(|j| j.enabled && j.approved)
            .filter(|j| {
                j.next_run
                    .as_deref()
                    .and_then(|n| chrono::DateTime::parse_from_rfc3339(n).ok())
                    .is_some_and(|n| n <= now)
            })
            .collect())
    }

    /// The user enables (which also approves) or disables a job.
    pub fn set_job_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        self.set_job_enabled_with_clock(id, enabled, chrono::Local::now)
    }

    #[cfg(test)]
    fn set_job_enabled_at(
        &self,
        id: &str,
        enabled: bool,
        now: chrono::DateTime<chrono::Local>,
    ) -> Result<bool> {
        self.set_job_enabled_with_clock(id, enabled, || now)
    }

    fn set_job_enabled_with_clock(
        &self,
        id: &str,
        enabled: bool,
        clock: impl FnOnce() -> chrono::DateTime<chrono::Local>,
    ) -> Result<bool> {
        self.transaction(|st| {
            let Some(job) = st.get_job(id)? else { return Ok(false); };
            if !enabled {
                return Ok(st.ex("UPDATE jobs SET enabled=0 WHERE id=?1", params![id])? > 0);
            }
            // Repeated enable must not discard legitimate downtime catch-up.
            if job.enabled && job.approved { return Ok(true); }
            // Read time after acquiring the SQLite writer boundary; waiting
            // for a busy writer must not leave the next slot in the past.
            let now = clock();
            let next = match job.cron.as_deref() {
                Some(cron) => crate::jobs::first_run(Some(cron), None, now)?,
                None => {
                    let error = "one-shot job has expired or completed; use jobs run ID explicitly or create a new schedule";
                    let at = job.next_run.as_deref().context(error)?;
                    crate::jobs::parse_at(at, now).context(error)?
                }
            };
            Ok(st.ex("UPDATE jobs SET enabled=1, approved=1, next_run=?2 WHERE id=?1", params![id, next.to_rfc3339()])? > 0)
        })
    }

    /// Record a firing and advance its schedule only if the snapshot is current.
    pub fn job_ran(
        &self,
        job: &formless_protocol::JobInfo,
        status: &str,
        next_run: Option<&str>,
    ) -> Result<()> {
        self.ex(
            "UPDATE jobs SET last_run=?2, last_status=?3,
               next_run=CASE WHEN cron IS ?4 AND next_run IS ?5 THEN ?6 ELSE next_run END,
               enabled=CASE WHEN cron IS ?4 AND next_run IS ?5 AND ?6 IS NULL THEN 0 ELSE enabled END
             WHERE id=?1",
            params![job.id, now(), status, job.cron, job.next_run, next_run],
        )?;
        Ok(())
    }

    /// Pause a scheduler failure without consuming its due occurrence.
    pub(crate) fn pause_job(&self, id: &str, status: &str) -> Result<()> {
        self.ex(
            "UPDATE jobs SET enabled=0, last_run=?2, last_status=?3 WHERE id=?1",
            params![id, now(), status],
        )?;
        Ok(())
    }

    /// A firing's Run ended: its outcome becomes the job's last status.
    pub fn job_ran_status(&self, id: &str, status: &str) -> Result<()> {
        self.ex(
            "UPDATE jobs SET last_status=?2 WHERE id=?1
             AND NOT (enabled=0 AND last_status LIKE 'paused: %')",
            params![id, status],
        )?;
        Ok(())
    }

    pub fn delete_job(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM jobs WHERE id=?1", params![id])?
            > 0)
    }

    /// Whether any job is waiting to run (keeps the daemon up when the
    /// user enabled `daemon.keep_alive_for_jobs`).
    pub fn has_active_jobs(&self) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE enabled=1 AND approved=1 AND next_run IS NOT NULL)",
            [],
            |r| r.get(0),
        )?)
    }

    /// Queue a Tool for the optimiser (persisted; no duplicates).
    pub fn enqueue_optimise(&self, tool_id: &str) -> Result<()> {
        self.ex(
            "INSERT OR IGNORE INTO optimiser_queue(tool_id, queued_at) VALUES(?1, ?2)",
            params![tool_id, now()],
        )?;
        Ok(())
    }

    /// Queued Tools, oldest first.
    pub fn optimise_queue(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT tool_id FROM optimiser_queue ORDER BY queued_at, rowid")?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn dequeue_optimise(&self, tool_id: &str) -> Result<()> {
        self.ex(
            "DELETE FROM optimiser_queue WHERE tool_id=?1",
            params![tool_id],
        )?;
        Ok(())
    }

    /// Whether a Tool is in use: an Invocation still running, or used by
    /// one of `active_runs` (SPEC §8.3: the optimiser waits only for those).
    pub fn tool_busy(&self, tool_id: &str, active_runs: &[String]) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE tool_id=?1
               AND (status='running' OR run_id IN (SELECT value FROM json_each(?2))))",
            params![tool_id, serde_json::to_string(active_runs)?],
            |r| r.get(0),
        )?)
    }

    /// Token use for a Run (`run_id`) or a whole Session, per model, and
    /// the steps: (model, prompt, completion, cached) rows plus steps.
    pub fn usage_rows(
        &self,
        session_id: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<(Vec<ModelUsage>, i64)> {
        let mut stmt = self.ps(
            "SELECT provider, model, SUM(prompt_tokens), SUM(completion_tokens), SUM(cached_tokens),
               SUM(cache_write_tokens), CASE WHEN COUNT(cost)=COUNT(*) THEN SUM(cost) END, MAX(cost_unknown) FROM run_usage
             WHERE (?1 IS NULL OR session_id=?1) AND (?2 IS NULL OR run_id=?2) GROUP BY provider, model, (cost IS NULL), cost_unknown",
        )?;
        let rows = stmt
            .query_map(params![session_id, run_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let steps: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(steps),0) FROM runs WHERE (?1 IS NULL OR session_id=?1) AND (?2 IS NULL OR id=?2)",
            params![session_id, run_id],
            |r| r.get(0),
        )?;
        Ok((rows, steps))
    }

    pub(crate) fn run_usd_ancestor_ids(&self, run_id: &str) -> Result<Vec<String>> {
        // UNION visits each stored Run once. A same-Session walk must reach a
        // root: a broken link or repeated edge must not truncate charged spend.
        let mut stmt = self.conn.prepare(
            "WITH RECURSIVE lineage(id, session_id, parent_id) AS (
               SELECT id, session_id, run_usd_parent_id FROM runs WHERE id=?1
               UNION
               SELECT p.id, p.session_id, p.run_usd_parent_id FROM runs p
               JOIN lineage child ON p.id=child.parent_id AND p.session_id=child.session_id
             )
             SELECT id, parent_id IS NULL FROM lineage",
        )?;
        let mut rows = stmt.query(params![run_id])?;
        let mut ancestors = Vec::new();
        let mut has_run = false;
        let mut rooted = false;
        while let Some(row) = rows.next()? {
            has_run = true;
            let id: String = row.get(0)?;
            rooted |= row.get::<_, bool>(1)?;
            if id != run_id {
                ancestors.push(id);
            }
        }
        // Standalone usage (such as branch summaries) has no Run row.
        anyhow::ensure!(
            !has_run || rooted,
            "cannot verify prior Run spend: inconsistent Run lineage"
        );
        Ok(ancestors)
    }

    pub(crate) fn run_usd_usage_rows(&self, run_id: &str) -> Result<Vec<ModelUsage>> {
        let (mut rows, _) = self.usage_rows(None, Some(run_id))?;
        for ancestor in self.run_usd_ancestor_ids(run_id)? {
            let (mut ancestor_rows, _) = self.usage_rows(None, Some(&ancestor))?;
            rows.append(&mut ancestor_rows);
        }
        Ok(rows)
    }

    /// Error of the immediately preceding Run only when it was explicitly
    /// resumed. A fresh message after a paused/completed Run resets guidance.
    pub fn previous_resumed_run_error(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT CASE WHEN status='resumed' THEN error END FROM runs
             WHERE session_id=?1 AND rowid<(SELECT rowid FROM runs WHERE id=?2 AND session_id=?1)
             ORDER BY rowid DESC LIMIT 1",
                params![session_id, run_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Record why a Run stopped.
    pub fn run_error(&self, run_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT error FROM runs WHERE id=?1", params![run_id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .ok()
            .flatten())
    }

    pub fn set_run_error(&self, run_id: &str, error: &str) -> Result<()> {
        self.ex(
            "UPDATE runs SET error=?2 WHERE id=?1",
            params![run_id, error],
        )?;
        Ok(())
    }

    /// Read the live Session and latest Run status with strict SQL errors.
    /// `None` means the Session is unavailable, not that it has no Run.
    pub(crate) fn idle_step_off_status(&self, session_id: &str) -> Result<Option<bool>> {
        Ok(self
            .conn
            .query_row(
                "SELECT (SELECT status FROM runs WHERE session_id=sessions.id
                     ORDER BY created_at DESC, rowid DESC LIMIT 1)
               FROM sessions WHERE id=?1 AND deleted_at IS NULL",
                params![session_id],
                |row| {
                    let status = row.get::<_, Option<String>>(0)?;
                    Ok(matches!(
                        status.as_deref(),
                        None | Some("completed" | "abandoned" | "failed")
                    ))
                },
            )
            .optional()?)
    }

    /// The Session's last Run when it stopped unfinished (interrupted or
    /// paused): (id, status, reason).
    pub fn unfinished_last_run(
        &self,
        session_id: &str,
    ) -> Result<Option<(String, String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, status, error FROM runs WHERE session_id=?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok()
            .filter(|(_, s, _): &(String, String, String)| s == "interrupted" || s == "paused"))
    }

    /// Record one finished sub-agent task for routing (SPEC §4.6).
    #[allow(clippy::too_many_arguments)]
    pub fn record_task(
        &self,
        role: &str,
        model: &str,
        session_id: &str,
        run_id: &str,
        task_hash: &str,
        ms: i64,
        tokens: i64,
        turns: i64,
        outcome: &str,
    ) -> Result<()> {
        self.record_task_with_id(
            &uuid::Uuid::new_v4().to_string(),
            role,
            model,
            session_id,
            run_id,
            task_hash,
            ms,
            tokens,
            turns,
            outcome,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_task_with_id(
        &self,
        id: &str,
        role: &str,
        model: &str,
        session_id: &str,
        run_id: &str,
        task_hash: &str,
        ms: i64,
        tokens: i64,
        turns: i64,
        outcome: &str,
    ) -> Result<()> {
        self.ex(
            "INSERT INTO task_stats(id,role,model,session_id,run_id,task_hash,ms,tokens,turns,outcome,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![id, role, model, session_id, run_id, task_hash, ms, tokens, turns, outcome, now()],
        )?;
        Ok(())
    }

    /// A Run verdict applies to its completed primary task only. Compute it
    /// inside the same write transaction as either the insert or the feedback,
    /// so the order in which the two arrive does not change the result.
    fn completed_primary_outcome(&self, session_id: &str, run_id: &str) -> Result<String> {
        Ok(self.conn.query_row(
            "SELECT CASE WHEN rating='bad' THEN 'rated_bad'
                         WHEN followup IN ('edited','corrected') THEN followup
                         ELSE 'completed' END
             FROM runs WHERE id=?1 AND session_id=?2",
            params![run_id, session_id],
            |row| row.get(0),
        )?)
    }

    fn sync_primary_feedback(&self, session_id: &str, run_id: &str) -> Result<()> {
        let outcome = self.completed_primary_outcome(session_id, run_id)?;
        // Child tasks have their own nonempty hash and independent verdict.
        self.ex(
            "UPDATE task_stats SET outcome=?3
             WHERE run_id=?1 AND session_id=?2 AND task_hash=''
               AND outcome IN ('completed','edited','corrected','rated_bad') AND outcome<>?3",
            params![run_id, session_id, outcome],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_primary_task_with_id(
        &self,
        id: &str,
        role: &str,
        model: &str,
        session_id: &str,
        run_id: &str,
        ms: i64,
        tokens: i64,
        turns: i64,
        outcome: &str,
    ) -> Result<()> {
        self.transaction(|st| {
            let verdict;
            let outcome = if outcome == "completed" {
                verdict = st.completed_primary_outcome(session_id, run_id)?;
                &verdict
            } else {
                outcome
            };
            st.record_task_with_id(
                id, role, model, session_id, run_id, "", ms, tokens, turns, outcome,
            )
        })
    }

    /// The same task started again in the same Run: the earlier result was
    /// not good enough, so it no longer counts as good.
    pub fn mark_task_respawned(&self, role: &str, run_id: &str, task_hash: &str) -> Result<()> {
        self.ex(
            "UPDATE task_stats SET outcome='respawned' WHERE role=?1 AND run_id=?2 AND task_hash=?3 AND task_hash<>'' AND outcome='completed'",
            params![role, run_id, task_hash],
        )?;
        Ok(())
    }

    /// Per-model task stats of a role.
    pub fn task_stats(&self, role: &str) -> Result<Vec<crate::routing::TaskStat>> {
        let mut stmt = self.ps(
            "SELECT model, COUNT(*), SUM(outcome='completed'), AVG(ms), AVG(tokens) FROM task_stats WHERE role=?1 GROUP BY model",
        )?;
        let rows = stmt
            .query_map(params![role], |r| {
                Ok(crate::routing::TaskStat {
                    model: r.get(0)?,
                    samples: r.get(1)?,
                    good: r.get(2)?,
                    avg_ms: r.get(3)?,
                    avg_tokens: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Log an agent change to the harness (SPEC §7.13).
    pub fn record_harness_change(
        &self,
        op: &str,
        target: &str,
        before: &serde_json::Value,
        after: &serde_json::Value,
        tool: &str,
        reason: &str,
    ) -> Result<String> {
        let (before, after, created) = (before.to_string(), after.to_string(), now());
        insert_short_id('h', "harness change", uuid::Uuid::new_v4, |id| {
            self.ex(
                "INSERT INTO harness_changes(id,op,target,before,after,tool,reason,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(id) DO NOTHING",
                params![id, op, target, before, after, tool, reason, created],
            )
        })
    }

    /// Harness changes, newest first.
    pub fn harness_changes(&self, limit: usize) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.ps(
            "SELECT id, op, target, before, after, tool, reason, undone, created_at FROM harness_changes
             ORDER BY created_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                let parse = |s: String| serde_json::from_str(&s).unwrap_or(serde_json::Value::Null);
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?, "op": r.get::<_, String>(1)?,
                    "target": r.get::<_, String>(2)?, "before": parse(r.get(3)?),
                    "after": parse(r.get(4)?), "tool": r.get::<_, String>(5)?,
                    "reason": r.get::<_, String>(6)?, "undone": r.get::<_, i64>(7)? != 0,
                    "created_at": r.get::<_, String>(8)?,
                }))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn mark_harness_undone(&self, id: &str) -> Result<()> {
        self.ex(
            "UPDATE harness_changes SET undone=1 WHERE id=?1",
            params![id],
        )?;
        Ok(())
    }

    /// One model call made in a Run (a step).
    pub fn run_steps(&self, run_id: &str) -> Result<i64> {
        self.conn
            .query_row("SELECT steps FROM runs WHERE id=?1", params![run_id], |r| {
                r.get(0)
            })
            .context("cannot read the Run's step count")
    }

    pub fn bump_run_steps(&self, run_id: &str) -> Result<()> {
        let changed = self
            .conn
            .execute("UPDATE runs SET steps=steps+1 WHERE id=?1", params![run_id])?;
        anyhow::ensure!(changed == 1, "missing Run while recording a provider step");
        Ok(())
    }

    /// Mark a Session's latest finished Run as not having met the user's
    /// goal: `edited` (the user edited and re-ran) or `corrected` (the next
    /// message reads like "that's wrong"). The first follow-up wins.
    pub fn mark_last_run_followup(&self, session_id: &str, followup: &str) -> Result<()> {
        self.mark_followup_after(session_id, followup, None)
    }

    // An unanswered/newer task must not downgrade a previous Run whose
    // recorded transcript ended before this answer. Legacy Runs lack anchors.
    fn mark_followup_after(
        &self,
        session_id: &str,
        followup: &str,
        prompt_seq: Option<i64>,
    ) -> Result<()> {
        self.transaction(|st| {
            let changed: Option<String> = st
                .conn
                .query_row(
                    "UPDATE runs SET followup=?2 WHERE id=(SELECT id FROM runs WHERE session_id=?1
                   ORDER BY created_at DESC, rowid DESC LIMIT 1) AND followup=''
                     AND (?3 IS NULL OR end_message_seq IS NULL OR end_message_seq>?3) RETURNING id",
                    params![session_id, followup, prompt_seq],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(run_id) = changed {
                st.sync_primary_feedback(session_id, &run_id)?;
            }
            Ok(())
        })
    }

    /// Record what `path` held before a Run first changed it: `existed`
    /// false for a new file; `before` its bytes when `kept` (small enough
    /// and a regular file). Later changes in the same Run keep the first.
    pub fn snapshot_run_file(
        &self,
        session_id: &str,
        run_id: &str,
        path: &str,
        existed: bool,
        before: Option<&[u8]>,
    ) -> Result<()> {
        self.snapshot_run_file_with_metadata(session_id, run_id, path, existed, before, None)
    }

    /// Bytes and their descriptor-bound metadata are a single immutable first
    /// snapshot. In particular, a later call must never fill a legacy NULL with
    /// permissions observed after the original change.
    pub(crate) fn snapshot_run_file_with_metadata(
        &self,
        session_id: &str,
        run_id: &str,
        path: &str,
        existed: bool,
        before: Option<&[u8]>,
        metadata: Option<&str>,
    ) -> Result<()> {
        self.ex(
            "INSERT OR IGNORE INTO run_files(run_id,session_id,path,existed,kept,before,created_at,before_metadata)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                run_id,
                session_id,
                path,
                existed,
                !existed || before.is_some(),
                before,
                now(),
                metadata
            ],
        )?;
        Ok(())
    }

    /// The files a Run changed: (path, existed before, revertible, bytes
    /// before), in the order first touched.
    #[allow(clippy::type_complexity)]
    pub fn run_files(&self, run_id: &str) -> Result<Vec<(String, bool, bool, Option<Vec<u8>>)>> {
        let mut stmt = self.ps(
            "SELECT path, existed, kept, before FROM run_files WHERE run_id=?1 ORDER BY rowid",
        )?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The latest Run with recorded paths or a durable untracked-write caveat.
    /// Paths survive expiry and rewind, so this never falls back to older edits.
    pub fn last_run_with_files(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row(
            "SELECT r.id FROM runs r JOIN sessions s ON s.id=r.session_id
             WHERE r.session_id=?1 AND s.deleted_at IS NULL AND
             (r.untracked_writes_possible=1 OR EXISTS(SELECT 1 FROM run_files f WHERE f.run_id=r.id))
             ORDER BY r.created_at DESC,r.rowid DESC LIMIT 1",
            params![session_id], |r| r.get(0),
        ).optional()?)
    }

    /// Finished calls in a Run: (name, count, failed), including nested
    /// Invocations and built-ins. Unfinished calls are counted separately.
    pub fn run_calls(&self, run_id: &str) -> Result<Vec<(String, i64, i64)>> {
        let mut stmt = self.ps("SELECT name, COUNT(*), SUM(failed) FROM (
               SELECT t.name AS name, (i.status <> 'success') AS failed
                 FROM invocations i JOIN tools t ON t.id=i.tool_id
                WHERE i.run_id=?1 AND i.status NOT IN ('running','pending')
               UNION ALL
               SELECT name, (ok=0) FROM builtin_calls WHERE run_id=?1)
             GROUP BY name ORDER BY COUNT(*) DESC, name")?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The authoritative item list, with legacy metadata kept separately.
    pub fn session_plan(&self, session_id: &str) -> Result<Vec<formless_protocol::PlanItem>> {
        self.session_plan_snapshot(session_id)
            .map(|(items, _)| items)
    }

    /// Legacy fixture/import compatibility. Live agents must supply their Run.
    pub fn set_session_plan(
        &self,
        session_id: &str,
        items: &[formless_protocol::PlanItem],
    ) -> Result<()> {
        self.set_legacy_plan(session_id, items)
    }

    /// Roughly what fills the database, in bytes of stored text/blobs.
    pub fn content_bytes(&self) -> Result<serde_json::Value> {
        let sum = |sql: &str| -> Result<i64> {
            Ok(self
                .conn
                .query_row(sql, [], |r| r.get::<_, Option<i64>>(0))?
                .unwrap_or(0))
        };
        Ok(serde_json::json!({
            "messages": sum("SELECT SUM(formless_utf8_bytes(content) + COALESCE(formless_utf8_bytes(meta),0)) FROM messages")?,
            "invocations": sum("SELECT SUM(formless_utf8_bytes(input) + formless_utf8_bytes(output) + formless_utf8_bytes(error) + formless_utf8_bytes(served_models)) FROM invocations")?,
            "tool_versions": sum("SELECT SUM(formless_utf8_bytes(code) + formless_utf8_bytes(input_schema) + formless_utf8_bytes(output_schema)) FROM tool_versions")?,
            "run_files": sum("SELECT SUM(COALESCE(length(before),0)) FROM run_files")?,
            "routing": self.routing_receipt_usage()?,
        }))
    }

    /// Unused pages VACUUM would give back.
    pub fn free_bytes(&self) -> Result<u64> {
        let free: i64 = self
            .conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        let size: i64 = self.conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        Ok((free * size).max(0) as u64)
    }

    pub(crate) fn maintenance_checkpoint(
        &self,
        truncate_when_idle: bool,
    ) -> Result<DatabaseMaintenanceStats> {
        self.maintenance_checkpoint_inner(truncate_when_idle, |_| Ok(()))
    }

    #[cfg(test)]
    pub(crate) fn maintenance_checkpoint_with_hook(
        &self,
        truncate_when_idle: bool,
        before_maintenance: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<DatabaseMaintenanceStats> {
        self.maintenance_checkpoint_inner(truncate_when_idle, before_maintenance)
    }

    fn maintenance_checkpoint_inner(
        &self,
        truncate_when_idle: bool,
        before_maintenance: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<DatabaseMaintenanceStats> {
        let mut timeout = ScopedBusyTimeout::nonblocking(&self.conn)?;
        let maintenance_result = (|| {
            before_maintenance(&self.conn)?;
            let mut stats = DatabaseMaintenanceStats::default();
            match self
                .conn
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                }) {
                Ok((busy, _, checkpointed)) => {
                    stats.checkpointed_pages = checkpointed.max(0);
                    stats.maintenance_busy = busy != 0;
                }
                Err(error) if is_sqlite_busy_or_locked(&error) => {
                    stats.maintenance_busy = true;
                }
                Err(error) => return Err(error.into()),
            }

            let mut optimize_error = None;
            if truncate_when_idle && !stats.maintenance_busy {
                match self.conn.execute_batch("PRAGMA optimize;") {
                    Ok(()) => {}
                    Err(error) if is_sqlite_busy_or_locked(&error) => {
                        stats.maintenance_busy = true;
                    }
                    Err(error) => optimize_error = Some(error),
                }
                if !stats.maintenance_busy {
                    stats.truncate_attempted = true;
                    match self
                        .conn
                        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, i64>(1)?,
                                row.get::<_, i64>(2)?,
                            ))
                        }) {
                        Ok((busy, _, truncated)) => {
                            stats.truncate_busy = busy != 0;
                            stats.maintenance_busy = busy != 0;
                            stats.checkpointed_pages += truncated.max(0);
                        }
                        Err(error) if is_sqlite_busy_or_locked(&error) => {
                            stats.truncate_busy = true;
                            stats.maintenance_busy = true;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }

            match self
                .conn
                .query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))
            {
                Ok(page_size) => stats.page_size = page_size,
                Err(error) if is_sqlite_busy_or_locked(&error) => {
                    stats.maintenance_busy = true;
                }
                Err(error) => return Err(error.into()),
            }
            match self
                .conn
                .query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))
            {
                Ok(freelist_pages) => stats.freelist_pages = freelist_pages,
                Err(error) if is_sqlite_busy_or_locked(&error) => {
                    stats.maintenance_busy = true;
                }
                Err(error) => return Err(error.into()),
            }
            if let Some(error) = optimize_error {
                return Err(error.into());
            }
            Ok(stats)
        })();
        timeout.restore()?;
        maintenance_result
    }

    #[cfg(test)]
    pub(crate) fn busy_timeout_millis(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))?)
    }

    #[cfg(test)]
    pub(crate) fn set_busy_timeout_millis(&self, timeout_ms: u64) -> Result<()> {
        self.conn
            .busy_timeout(std::time::Duration::from_millis(timeout_ms))?;
        Ok(())
    }

    pub fn vacuum(&self) -> Result<()> {
        self.conn.execute_batch("VACUUM")?;
        Ok(())
    }

    /// A consistent copy of the whole database (WAL included) at `dest`.
    /// Existing snapshots are never removed or replaced.
    pub fn backup_into(&self, dest: &Path) -> Result<()> {
        if dest.exists() {
            return Err(anyhow!(
                "backup destination already exists: {}",
                dest.display()
            ));
        }
        self.conn
            .execute("VACUUM INTO ?1", params![dest.to_string_lossy()])
            .with_context(|| format!("back up database to {}", dest.display()))?;
        Ok(())
    }

    pub(crate) fn backup_incrementally_into(
        &self,
        dest: &Path,
        compact: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        if dest.exists() {
            return Err(anyhow!(
                "backup destination already exists: {}",
                dest.display()
            ));
        }
        let copied = (|| -> Result<()> {
            {
                let mut target = Connection::open(dest)
                    .with_context(|| format!("open backup {}", dest.display()))?;
                let backup = rusqlite::backup::Backup::new(&self.conn, &mut target)
                    .context("start incremental database backup")?;
                backup
                    .run_to_completion(128, std::time::Duration::from_millis(10), None)
                    .context("copy incremental database backup")?;
            }
            Ok(())
        })();
        if let Err(error) = copied {
            let _ = std::fs::remove_file(dest);
            for suffix in ["-wal", "-shm", "-journal"] {
                let sidecar = PathBuf::from(format!("{}{suffix}", dest.display()));
                let _ = std::fs::remove_file(sidecar);
            }
            return Err(error);
        }
        if let Err(error) = compact(dest).context("compact incremental database backup") {
            tracing::warn!(
                "could not compact incremental database backup {}; retaining copied snapshot: {error:#}",
                dest.display()
            );
        }
        Ok(())
    }

    pub(crate) fn vacuum_database(file: &Path) -> Result<()> {
        let conn = Connection::open(file).with_context(|| format!("open db {}", file.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("VACUUM")
            .with_context(|| format!("vacuum database {}", file.display()))?;
        Ok(())
    }

    /// Drop restoration authority after rewind, retaining the path as a tombstone.
    /// Internal compatibility wrapper; live routes validate ownership first.
    pub fn forget_run_file(&self, run_id: &str, path: &str) -> Result<()> {
        self.ex(
            "UPDATE run_files SET kept=0,before=NULL,before_metadata=NULL,not_kept_reason='Already rewound' WHERE run_id=?1 AND path=?2",
            params![run_id, path],
        )?;
        Ok(())
    }

    /// Do not skip an unrated result or attribute its predecessor's verdict
    /// to a newer, unfinished Run. Free text stays out of Session snapshots.
    pub(crate) fn last_finished_run(&self, session: &str) -> Result<Option<serde_json::Value>> {
        Ok(self
            .ps("SELECT id, rating FROM runs WHERE session_id=?1
             AND status NOT IN ('running','paused','resumed')
             ORDER BY created_at DESC, rowid DESC LIMIT 1")?
            .query_row(params![session], |row| {
                Ok(serde_json::json!({
                    "run_id": row.get::<_, String>(0)?,
                    "rating": row.get::<_, String>(1)?,
                }))
            })
            .optional()?)
    }

    /// Rate a Session's latest finished Run (or `run_id`): "good", "bad"
    /// or "" to clear, with an optional comment. A bad rating counts as
    /// the `rated_bad` outcome for Run metrics and the primary role's
    /// routing stats (SPEC §8.7, §4.6). Running, paused and resumed Runs
    /// cannot receive a new rating, but an existing legacy rating on one may
    /// be cleared. Default selection also considers newer unfinished Runs
    /// with existing ratings; new ratings there are rejected instead of
    /// falling through to an older finished Run. Returns the selected Run's id.
    pub fn rate_run(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        rating: &str,
        comment: Option<&str>,
    ) -> Result<Option<String>> {
        self.transaction(|st| {
            let prior: Option<(String, bool)> = st
                .conn
                .query_row(
                    "SELECT id, rating='bad' FROM runs WHERE session_id=?2
                   AND id=COALESCE(?1, (SELECT id FROM runs WHERE session_id=?2
                       AND (status NOT IN ('running','paused','resumed') OR rating<>'')
                       ORDER BY created_at DESC, rowid DESC LIMIT 1))",
                    params![run_id, session_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((run_id, was_bad)) = prior else {
                return Ok(None);
            };
            let changed = st.ex(
                "UPDATE runs SET rating=?3, rating_comment=?4
                 WHERE id=?1 AND session_id=?2
                   AND (status NOT IN ('running','paused','resumed')
                     OR (?3='' AND rating<>''))",
                params![
                    run_id,
                    session_id,
                    rating,
                    comment.filter(|c| !rating.is_empty() && !c.trim().is_empty())
                ],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            st.sync_primary_feedback(session_id, &run_id)?;
            if was_bad && rating != "bad" {
                // Older versions also changed completed child rows to rated_bad.
                // Undo only that legacy transition, not native child outcomes.
                st.ex(
                    "UPDATE task_stats SET outcome='completed'
                     WHERE run_id=?1 AND session_id=?2 AND task_hash<>'' AND outcome='rated_bad'",
                    params![run_id, session_id],
                )?;
            }
            Ok(Some(run_id))
        })
    }

    /// Per-Run metrics, newest first.
    pub fn record_forecast(
        &self,
        run_id: &str,
        forecast: &formless_protocol::RunForecast,
    ) -> Result<()> {
        self.ex(
            "INSERT INTO run_forecasts(run_id,forecast) VALUES(?1,?2)",
            params![run_id, serde_json::to_string(forecast)?],
        )?;
        Ok(())
    }
    pub fn recorded_forecasts(&self) -> Result<Vec<(String, formless_protocol::RunForecast)>> {
        self.recorded_forecasts_limited(2000)
    }
    pub(crate) fn recorded_forecasts_limited(
        &self,
        limit: usize,
    ) -> Result<Vec<(String, formless_protocol::RunForecast)>> {
        if !self.has_forecast_history()? {
            return Ok(Vec::new());
        }
        let mut stmt =
            self.ps("SELECT run_id,forecast FROM run_forecasts ORDER BY rowid DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit.min(2000) as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.map(|r| {
            let (id, json) = r?;
            Ok((id, serde_json::from_str(&json)?))
        })
        .collect()
    }
    pub fn record_forecast_request(&self, run_id: &str, source: &str) -> Result<()> {
        if run_id.is_empty() {
            return Ok(());
        }
        self.ex("INSERT INTO forecast_request_counts(run_id,source,expected) SELECT ?1,?2,1 WHERE EXISTS(SELECT 1 FROM runs WHERE id=?1) ON CONFLICT(run_id,source) DO UPDATE SET expected=expected+1",params![run_id,source])?;
        Ok(())
    }
    pub fn forecast_usage_complete(&self, run_id: &str) -> Result<bool> {
        let (expected,main):(i64,i64)=self.conn.query_row("SELECT COALESCE(SUM(expected),0),COALESCE(SUM(CASE WHEN source='run' THEN expected ELSE 0 END),0) FROM forecast_request_counts WHERE run_id=?1",params![run_id],|r|Ok((r.get(0)?,r.get(1)?)))?;
        let (rows, known): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*),COALESCE(SUM(usage_complete),0) FROM run_usage WHERE run_id=?1",
            params![run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let steps = self.run_steps(run_id)?;
        Ok(forecast_report_storage::covered_requests(expected, rows, known) && main >= steps)
    }

    /// Check coverage for a branch's allocated Runs in one statement.
    /// Each aggregate streams one Run's indexed rows. Packing each pair keeps
    /// one scan per child table and avoids sorting the matched history.
    fn forecast_usage_complete_for_runs(&self, run_ids: &[String]) -> Result<bool> {
        if run_ids.is_empty() {
            return Ok(true);
        }
        let ids = serde_json::to_string(run_ids)?;
        let mut stmt = self.ps("SELECT
                 (SELECT json_array(
                     COALESCE(SUM(expected),0),
                     COALESCE(SUM(CASE WHEN source='run' THEN expected ELSE 0 END),0))
                  FROM forecast_request_counts WHERE run_id=w.value),
                 (SELECT json_array(COUNT(*),COALESCE(SUM(usage_complete),0))
                  FROM run_usage WHERE run_id=w.value),
                 r.steps
             FROM json_each(?1) AS w LEFT JOIN runs AS r ON r.id=w.value")?;
        let mut rows = stmt.query(params![ids])?;
        let mut complete = true;
        while let Some(row) = rows.next()? {
            let read_counts = |column| -> Result<(i64, i64)> {
                Ok(serde_json::from_str(row.get_ref(column)?.as_str()?)?)
            };
            let (expected, main) = read_counts(0)?;
            let (recorded, covered) = read_counts(1)?;
            let steps: i64 = row.get(2).context("cannot read the Run's step count")?;
            complete &=
                expected > 0 && expected == recorded && expected == covered && main >= steps;
        }
        Ok(complete)
    }

    pub fn forecast_models(&self, run_id: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .ps("SELECT DISTINCT provider,model FROM run_usage WHERE run_id=?1 AND source='run'")?;
        let rows = stmt.query_map(params![run_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    pub(crate) fn count_runs_for_session(&self, session_id: &str) -> Result<i64> {
        Ok(self
            .ps("SELECT COUNT(*) FROM runs WHERE session_id=?1")?
            .query_row(params![session_id], |r| r.get(0))?)
    }

    pub fn run_metrics(&self, limit: usize) -> Result<Vec<formless_protocol::RunMetricsInfo>> {
        self.run_metrics_for(None, limit, None)
    }

    /// Resolve literal prefixes, preferring an exact identity.
    pub fn inspect_run(&self, query: &str) -> Result<Option<serde_json::Value>> {
        if query.is_empty() {
            let any_run: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE id IS NOT NULL)",
                [],
                |row| row.get(0),
            )?;
            anyhow::ensure!(!any_run, "ambiguous Run id");
            return Ok(None);
        }
        self.read_transaction(|st| {
            if let Some(exact) = st.inspect_exact_run(query)? {
                return Ok(Some(exact));
            }
            let encoding: String = st.ps("PRAGMA encoding")?.query_row([], |row| row.get(0))?;
            let (sql, upper) = match encoding.as_str() {
                "UTF-8" => match run_id_prefix_end(query) {
                    Some(upper) => (RUN_ID_PREFIX_RANGE, Some(upper)),
                    None => (RUN_ID_PREFIX_TAIL, None),
                },
                // Restored databases can use UTF-16, whose binary byte order
                // differs from the scalar ordering used for the upper bound.
                _ => (RUN_ID_PREFIX_OTHER_ENCODING, None),
            };
            let mut stmt = st.ps(sql)?;
            let binds = rusqlite::params_from_iter(std::iter::once(query).chain(upper.as_deref()));
            let mut ids = stmt.query(binds)?;
            let Some(first) = ids.next()? else {
                return Ok(None);
            };
            let id: String = first.get(0)?;
            anyhow::ensure!(ids.next()?.is_none(), "ambiguous Run id");
            st.inspect_exact_run(&id)
        })
    }

    /// Only an individual Run detail request reads the free-text feedback.
    /// Resolve prefixes and read the feedback at the same SQLite snapshot.
    pub(crate) fn inspect_run_detail(&self, query: &str) -> Result<Option<serde_json::Value>> {
        self.read_transaction(|st| {
            let Some(mut run) = st.inspect_run(query)? else {
                return Ok(None);
            };
            let session = run["session_id"].as_str().context("Run has no Session")?;
            let feedback: Option<(String, Option<String>)> = st
                .ps("SELECT rating, CASE WHEN rating<>'' THEN rating_comment END
                 FROM runs JOIN sessions ON sessions.id=runs.session_id
                 WHERE runs.id=?1 AND runs.session_id=?2 AND sessions.deleted_at IS NULL")?
                .query_row(params![run["run_id"].as_str(), session], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            if let Some((rating, comment)) = feedback {
                run["rating"] = rating.into();
                run["rating_comment"] = comment.into();
            }
            Ok(Some(run))
        })
    }

    pub(crate) fn inspect_exact_run(&self, id: &str) -> Result<Option<serde_json::Value>> {
        let Some(mut run) = self.ps(RUN_INSPECT_EXACT)?.query_row(params![id], |r| Ok(serde_json::json!({
            "run_id":r.get::<_,String>(0)?, "session_id":r.get::<_,String>(1)?,
            "status":r.get::<_,String>(2)?, "error":r.get::<_,Option<String>>(3)?,
            "steps":r.get::<_,i64>(4)?, "created_at":r.get::<_,String>(5)?, "updated_at":r.get::<_,String>(6)?,
            "start_message_seq":r.get::<_,Option<i64>>(7)?, "end_message_seq":r.get::<_,Option<i64>>(8)?,
            "tool_calls":r.get::<_,i64>(9)?
        }))).optional()? else {
            return Ok(None);
        };
        let usage = self.run_usage(id)?;
        // Preserve the signed SQLite totals already returned by GetRun.
        run["prompt_tokens"] = serde_json::json!(usage.prompt_tokens as i64);
        run["completion_tokens"] = serde_json::json!(usage.completion_tokens as i64);
        run["cached_tokens"] = serde_json::json!(usage.cached_tokens);
        run["cache_write_tokens"] = serde_json::json!(usage.cache_write_tokens);
        run["reasoning_tokens"] = serde_json::json!(usage.reasoning_tokens);
        Ok(Some(run))
    }

    pub(crate) fn run_used_tool(&self, run_id: &str, tool_id: &str) -> Result<bool> {
        Ok(self.ps("SELECT EXISTS(SELECT 1 FROM invocations WHERE run_id=?1 AND tool_id=?2 AND status='success')")?
            .query_row(params![run_id, tool_id], |row| row.get(0))?)
    }

    pub fn run_metrics_for(
        &self,
        session_id: Option<&str>,
        limit: usize,
        since: Option<&str>,
    ) -> Result<Vec<formless_protocol::RunMetricsInfo>> {
        self.run_metrics_matching(session_id, limit, since, None)
    }

    /// One exact Run, independent of pagination or other Sessions' activity.
    /// Routing completion must not search an unrelated recent-results page.
    pub(crate) fn run_metric(
        &self,
        run_id: &str,
    ) -> Result<Option<formless_protocol::RunMetricsInfo>> {
        Ok(self
            .run_metrics_matching(None, 1, None, Some(run_id))?
            .into_iter()
            .next())
    }

    fn run_metrics_matching(
        &self,
        session_id: Option<&str>,
        limit: usize,
        since: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<Vec<formless_protocol::RunMetricsInfo>> {
        let mut stmt = self.ps(
            "SELECT r.id, r.session_id, r.status, r.followup, r.steps,
               (SELECT COUNT(*) FROM invocations i WHERE i.run_id=r.id),
               (SELECT COALESCE(SUM(prompt_tokens),0) FROM run_usage u WHERE u.run_id=r.id),
               (SELECT COALESCE(SUM(completion_tokens),0) FROM run_usage u WHERE u.run_id=r.id),
               r.created_at, r.updated_at, r.rating
             FROM runs r WHERE (?2 IS NULL OR r.session_id=?2) AND (?3 IS NULL OR r.created_at >= ?3)
               AND (?4 IS NULL OR r.id=?4)
             ORDER BY r.created_at DESC, r.rowid DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64, session_id, since, run_id], |r| {
                let (created, updated): (String, String) = (r.get(8)?, r.get(9)?);
                let duration_ms = run_duration_ms(&created, &updated);
                let status: String = r.get(2)?;
                let followup: String = r.get(3)?;
                let rating: String = r.get(10)?;
                Ok(formless_protocol::RunMetricsInfo {
                    run_id: r.get(0)?,
                    session_id: r.get(1)?,
                    // The user's explicit 👎 outranks inferred follow-ups.
                    outcome: if rating == "bad" {
                        "rated_bad".into()
                    } else if followup.is_empty() {
                        status.clone()
                    } else {
                        followup
                    },
                    rating,
                    status,
                    steps: r.get(4)?,
                    tool_calls: r.get(5)?,
                    prompt_tokens: r.get(6)?,
                    completion_tokens: r.get(7)?,
                    duration_ms,
                    created_at: created,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn set_run_status(&self, run_id: &str, status: &str) -> Result<()> {
        self.ex(
            "UPDATE runs SET status=?2, updated_at=?3,
             end_message_id=CASE WHEN end_message_seq IS NULL AND status='running' AND ?2 IN ('completed','paused','interrupted','failed','abandoned') THEN (SELECT id FROM messages WHERE session_id=runs.session_id ORDER BY seq DESC,rowid DESC LIMIT 1) ELSE end_message_id END,
             end_message_seq=CASE WHEN end_message_seq IS NULL AND status='running' AND ?2 IN ('completed','paused','interrupted','failed','abandoned') THEN (SELECT COALESCE(MAX(seq),0) FROM messages WHERE session_id=runs.session_id) ELSE end_message_seq END WHERE id=?1",
            params![run_id, status, now()],
        )?;
        Ok(())
    }
    pub fn create_subagent(
        &self,
        session_id: &str,
        run_id: &str,
        task: &str,
        depth: u32,
        model: &str,
    ) -> Result<SubagentInfo> {
        let id = uuid::Uuid::new_v4().to_string();
        let t = now();
        self.ex(
            "INSERT INTO subagents(id,session_id,run_id,task,depth,status,created_at,updated_at,model) VALUES(?1,?2,?3,?4,?5,'running',?6,?6,?7)",
            params![id, session_id, run_id, task, depth, t, model],
        )?;
        self.get_subagent(&id)?.context("sub-agent vanished")
    }

    fn row_subagent(r: &rusqlite::Row) -> rusqlite::Result<SubagentInfo> {
        Ok(SubagentInfo {
            model: r.get("model")?,
            served_model: r
                .get::<_, Option<String>>("served_model")?
                .and_then(|value| serde_json::from_str(&value).ok()),
            id: r.get("id")?,
            session_id: r.get("session_id")?,
            run_id: r.get("run_id")?,
            task: r.get("task")?,
            depth: r.get("depth")?,
            status: r.get("status")?,
            steps: r.get("steps")?,
            result: r.get("result")?,
            created_at: r.get("created_at")?,
            updated_at: r.get("updated_at")?,
        })
    }

    pub fn get_subagent(&self, id: &str) -> Result<Option<SubagentInfo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM subagents WHERE id=?1",
                params![id],
                Self::row_subagent,
            )
            .ok())
    }

    pub fn list_subagents(&self, session_id: &str) -> Result<Vec<SubagentInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM subagents WHERE session_id=?1 ORDER BY created_at, rowid")?;
        let rows = stmt
            .query_map(params![session_id], Self::row_subagent)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Append one provider-shaped message to a sub-agent's transcript.
    pub fn append_subagent_message(&self, subagent_id: &str, message: &Value) -> Result<()> {
        self.ex(
            "INSERT INTO subagent_messages(subagent_id,seq,message) VALUES(?1,(SELECT COALESCE(MAX(seq),0)+1 FROM subagent_messages WHERE subagent_id=?1),?2)",
            params![subagent_id, message.to_string()],
        )?;
        Ok(())
    }

    pub fn subagent_messages(&self, subagent_id: &str) -> Result<Vec<Value>> {
        let mut stmt = self
            .conn
            .prepare("SELECT message FROM subagent_messages WHERE subagent_id=?1 ORDER BY seq")?;
        let rows = stmt.query_map(params![subagent_id], |r| r.get::<_, String>(0))?;
        let mut messages = Vec::new();
        for row in rows {
            // Drop each raw string after parsing; the returned parsed transcript
            // remains complete. Row errors propagate; only malformed JSON skips.
            let raw = row?;
            if let Ok(message) = serde_json::from_str(&raw) {
                messages.push(message);
            }
        }
        Ok(messages)
    }

    pub fn set_subagent_steps(&self, id: &str, steps: i64) -> Result<()> {
        self.ex(
            "UPDATE subagents SET steps=?2, updated_at=?3 WHERE id=?1",
            params![id, steps, now()],
        )?;
        Ok(())
    }

    pub fn finish_subagent(
        &self,
        id: &str,
        status: &str,
        result: &str,
        model: &str,
        served_model: Option<&formless_protocol::ServedModelInfo>,
    ) -> Result<SubagentInfo> {
        let served_model = served_model.map(serde_json::to_string).transpose()?;
        self.ex(
            "UPDATE subagents SET status=?2, result=?3, updated_at=?4, model=?5, served_model=?6 WHERE id=?1",
            params![id, status, result, now(), model, served_model],
        )?;
        self.get_subagent(id)?.context("sub-agent vanished")
    }

    /// Record a Pending Invocation handle the agent was given (§6.2), so it
    /// can still be answered after a daemon restart.
    pub fn add_pending_handle(&self, handle: &str, session_id: &str, tool: &str) -> Result<()> {
        self.ex(
            "INSERT OR REPLACE INTO pending_handles(handle,session_id,tool_name,status,created_at) VALUES(?1,?2,?3,'pending',?4)",
            params![handle, session_id, tool, now()],
        )?;
        Ok(())
    }

    /// The handle's result was delivered (or dropped): forget it.
    pub fn remove_pending_handle(&self, handle: &str) -> Result<()> {
        self.ex(
            "DELETE FROM pending_handles WHERE handle=?1",
            params![handle],
        )?;
        Ok(())
    }

    /// (tool name, status) of a recorded handle.
    pub fn pending_handle(&self, handle: &str) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT tool_name, status FROM pending_handles WHERE handle=?1",
                params![handle],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok())
    }

    /// Recorded handle visible only within its owning Session.
    pub fn session_pending_handle(
        &self,
        session: &str,
        handle: &str,
    ) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT tool_name,status FROM pending_handles WHERE handle=?1 AND session_id=?2",
                params![handle, session],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Capture the old daemon's pending handles before accepting any new work.
    pub(crate) fn restart_handles(&self) -> Result<Vec<(String, String, String)>> {
        let mut query = self.ps(
            "SELECT session_id, handle, tool_name FROM pending_handles WHERE status='pending' ORDER BY session_id, created_at, handle",
        )?;
        let handles = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(handles)
    }

    #[cfg(test)]
    fn recover_pending_handle_notes(&self) -> Result<()> {
        self.write_restart_notes(&self.restart_handles()?)
    }

    /// Keep the session's restart notices and the corresponding handle status
    /// changes in the same commit, including when recovery itself is interrupted.
    pub(crate) fn write_restart_notes(&self, handles: &[(String, String, String)]) -> Result<()> {
        for session_handles in handles.chunk_by(|left, right| left.0 == right.0) {
            self.transaction(|st| {
                for (session_id, handle, tool) in session_handles {
                    if st.ex(
                        "UPDATE pending_handles SET status='interrupted' WHERE handle=?1 AND session_id=?2 AND status='pending'",
                        params![handle, session_id],
                    )? == 0 {
                        continue;
                    }
                    let note = format!(
                        "Invocation {handle} ({tool}) was interrupted by a daemon restart; its outcome \
                         is unknown and it was not re-run. Check its side effects or run it again."
                    );
                    st.append_message(session_id, "system-note", &note)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// On daemon startup: every handle still pending lost its in-memory
    /// work. Marks them interrupted and returns (handle, session, tool).
    pub fn interrupt_pending_handles(&self) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.ps(
            "SELECT handle, session_id, tool_name FROM pending_handles WHERE status='pending'",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        self.ex(
            "UPDATE pending_handles SET status='interrupted' WHERE status='pending'",
            [],
        )?;
        Ok(rows)
    }

    /// Queue a message to start its own Run after the current one (§5.3).
    pub fn enqueue_message(&self, session_id: &str, content: &str) -> Result<()> {
        self.enqueue_message_with_policy(session_id, content, false)
    }

    pub(crate) fn enqueue_outbox_message(&self, session_id: &str, content: &str) -> Result<()> {
        self.enqueue_message_with_policy(session_id, content, true)
    }

    fn enqueue_message_with_policy(
        &self,
        session_id: &str,
        content: &str,
        no_pending_attachments: bool,
    ) -> Result<()> {
        self.ex(
            "INSERT INTO queued_messages(session_id,content,created_at,no_pending_attachments) VALUES(?1,?2,?3,?4)",
            params![session_id, content, now(), no_pending_attachments],
        )?;
        Ok(())
    }

    pub(crate) fn durable_send_receipt(
        &self,
        session_id: &str,
        client_msg_id: &str,
    ) -> Result<Option<serde_json::Value>> {
        let outcome: Option<String> = self
            .conn
            .query_row(
                "SELECT outcome FROM durable_send_receipts WHERE session_id=?1 AND client_msg_id=?2",
                params![session_id, client_msg_id],
                |row| row.get(0),
            )
            .optional()?;
        outcome
            .map(|outcome| serde_json::from_str(&outcome).context("invalid durable send receipt"))
            .transpose()
    }

    pub(crate) fn record_durable_send_receipt(
        &self,
        session_id: &str,
        client_msg_id: &str,
        outcome: &serde_json::Value,
    ) -> Result<()> {
        self.ex(
            "INSERT INTO durable_send_receipts(session_id,client_msg_id,outcome) VALUES(?1,?2,?3)",
            params![session_id, client_msg_id, outcome.to_string()],
        )?;
        Ok(())
    }

    /// Remove and return the Session's oldest queued message.
    pub fn pop_queued_message(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self
            .pop_queued_message_with_policy(session_id)?
            .map(|(content, _)| content))
    }

    pub(crate) fn pop_queued_message_with_policy(
        &self,
        session_id: &str,
    ) -> Result<Option<(String, bool)>> {
        Ok(self.ps(
            "DELETE FROM queued_messages WHERE id=(SELECT id FROM queued_messages WHERE session_id=?1
               ORDER BY COALESCE(position,id),id LIMIT 1) RETURNING content,no_pending_attachments",
        )?.query_row([session_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
    }

    pub(crate) fn peek_queued_message_with_policy(
        &self,
        session_id: &str,
    ) -> Result<Option<(String, bool)>> {
        Ok(self
            .ps(
                "SELECT content,no_pending_attachments FROM queued_messages WHERE session_id=?1
               ORDER BY COALESCE(position,id),id LIMIT 1",
            )?
            .query_row([session_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?)
    }

    pub fn list_queued_messages(&self, session_id: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT content FROM queued_messages WHERE session_id=?1 ORDER BY COALESCE(position,id),id")?;
        let rows = stmt
            .query_map(params![session_id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(rows)
    }

    pub(crate) fn queued_message_sessions(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT q.session_id FROM queued_messages q
             JOIN sessions s ON s.id=q.session_id
             WHERE s.deleted_at IS NULL ORDER BY q.session_id",
        )?;
        let sessions = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(sessions)
    }

    /// The Session's queued messages with their ids, in send order.
    pub fn queued_items(&self, session_id: &str) -> Result<Vec<formless_protocol::QueuedMessage>> {
        let mut stmt =
            self.ps("SELECT id, content, revision FROM queued_messages WHERE session_id=?1 ORDER BY COALESCE(position,id),id")?;
        let rows = stmt
            .query_map(params![session_id], |r| {
                Ok(formless_protocol::QueuedMessage {
                    id: r.get(0)?,
                    content: r.get(1)?,
                    revision: Some(r.get(2)?),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Replace a queued message's text, or remove it (`None`). False when
    /// it is no longer queued (already sent).
    pub fn edit_queued(&self, session_id: &str, id: i64, content: Option<&str>) -> Result<bool> {
        let n = match content {
            Some(c) => self.ex(
                "UPDATE queued_messages SET content=?3, revision=revision+1 WHERE id=?1 AND session_id=?2",
                params![id, session_id, c],
            )?,
            None => self.ex(
                "DELETE FROM queued_messages WHERE id=?1 AND session_id=?2",
                params![id, session_id],
            )?,
        };
        Ok(n > 0)
    }

    /// A revision binds editable text and position. Reject a stale draft
    /// atomically even when there was no event on the editing connection.
    pub fn edit_queued_if_current(
        &self,
        session_id: &str,
        id: i64,
        revision: i64,
        content: &str,
    ) -> Result<bool> {
        Ok(self.ex(
            "UPDATE queued_messages SET content=?4, revision=revision+1 WHERE session_id=?1 AND id=?2 AND revision=?3",
            params![session_id, id, revision, content],
        )? > 0)
    }

    /// Move a queued message one place without changing its identity or text.
    pub fn move_queued(&self, session_id: &str, id: i64, up: bool) -> Result<Option<i64>> {
        self.transaction(|st| {
            let Some(position) = st.ps("SELECT COALESCE(position,id) FROM queued_messages WHERE session_id=?1 AND id=?2")?
                .query_row(params![session_id, id], |row| row.get::<_, i64>(0)).optional()? else {
                return Ok(None);
            };
            let neighbor = if up {
                "SELECT id, COALESCE(position,id) FROM queued_messages WHERE session_id=?1 AND COALESCE(position,id)<?2 ORDER BY COALESCE(position,id) DESC,id DESC LIMIT 1"
            } else {
                "SELECT id, COALESCE(position,id) FROM queued_messages WHERE session_id=?1 AND COALESCE(position,id)>?2 ORDER BY COALESCE(position,id),id LIMIT 1"
            };
            let Some((other, other_position)) = st.ps(neighbor)?
                .query_row(params![session_id, position], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))).optional()? else {
                return Ok(None);
            };
            st.ex(
                "UPDATE queued_messages SET position=CASE id WHEN ?2 THEN ?4 ELSE ?5 END, revision=revision+1
                 WHERE session_id=?1 AND id IN (?2,?3)",
                params![session_id, id, other, other_position, position],
            )?;
            Ok(Some(id))
        })
    }

    pub fn clear_queued_messages(&self, session_id: &str) -> Result<()> {
        self.ex(
            "DELETE FROM queued_messages WHERE session_id=?1",
            params![session_id],
        )?;
        Ok(())
    }

    /// The Session's most recent Run as (run id, status).
    pub fn last_run(&self, session_id: &str) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, status FROM runs WHERE session_id=?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok())
    }

    /// Forget the Anthropic thinking stored on a Session's tool-call turns
    /// (the endpoint rejected it): it is not replayed again.
    pub fn drop_thinking_blocks(&self, session_id: &str) -> Result<usize> {
        // Collect before any writes, in the original sequence order. Keep id
        // conversion strict and meta conversion-to-missing like row_msg.
        // Unused message columns (including corrupt content) are no longer
        // decoded; this deliberately narrows the corrupt-row error surface.
        let messages = {
            let mut statement = self
                .conn
                .prepare("SELECT id, meta FROM messages WHERE session_id=?1 ORDER BY seq")?;
            let rows = statement
                .query_map(params![session_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1).ok().flatten(),
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let mut changed = 0;
        for (id, metadata) in messages {
            let Some(mut meta) = metadata
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            else {
                continue;
            };
            if meta
                .as_object_mut()
                .and_then(|o| o.remove("thinking_blocks"))
                .is_some()
            {
                changed += self.ex(
                    "UPDATE messages SET meta=?3 WHERE session_id=?1 AND id=?2",
                    params![session_id, id, meta.to_string()],
                )?;
            }
        }
        if changed > 0 {
            self.note_rewrite();
        }
        Ok(changed)
    }

    /// Tool calls of the latest assistant tool-call turn that never got a
    /// result (the Run stopped mid-batch), as (call id, tool name).
    pub fn dangling_tool_calls(&self, session_id: &str) -> Result<Vec<(String, String)>> {
        let msgs = self.list_messages(session_id)?;
        Self::dangling_tool_calls_in_messages(&msgs)
    }

    fn dangling_tool_calls_in_messages(msgs: &[MessageInfo]) -> Result<Vec<(String, String)>> {
        let Some(pos) = msgs.iter().rposition(|m| {
            m.role == "assistant"
                && m.meta
                    .as_deref()
                    .is_some_and(|meta| meta.contains("\"tool_calls\""))
        }) else {
            return Ok(Vec::new());
        };
        let meta: Value = serde_json::from_str(msgs[pos].meta.as_deref().unwrap_or("{}"))?;
        let answered: std::collections::HashSet<String> = msgs[pos + 1..]
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| {
                let meta: Value = serde_json::from_str(m.meta.as_deref()?).ok()?;
                meta["tool_call_id"].as_str().map(str::to_string)
            })
            .collect();
        Ok(meta["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let id = c["id"].as_str()?;
                (!answered.contains(id)).then(|| {
                    (
                        id.to_string(),
                        c["function"]["name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                    )
                })
            })
            .collect())
    }

    /// On daemon startup, runs left 'running' were interrupted by a crash (SPEC §9.5).
    pub fn mark_orphan_runs_interrupted(&self) -> Result<usize> {
        // In-flight invocations: outcome unknown, never re-executed (§9.5).
        let _ = self.ex(
            "UPDATE invocations SET status='interrupted', tag='interrupted' WHERE status='running'",
            [],
        );
        let _ = self.ex(
            "UPDATE subagents SET status='interrupted', updated_at=?1 WHERE status='running'",
            params![now()],
        );
        self.ex("UPDATE scripts SET status='interrupted',error='the daemon stopped while this script was running' WHERE status='running'", [])?;
        self.ex(
            "UPDATE runs SET status='interrupted', error='the daemon stopped while this Run was going', updated_at=?1 WHERE status='running'",
            params![now()],
        )
    }

    pub fn save_checkpoint(
        &self,
        session_id: &str,
        summary: &str,
        up_to_seq: i64,
    ) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        // Read metadata only, one row at a time: compaction must not reload
        // arbitrarily large historical Tool payloads or accumulate origins.
        let mut origins = std::collections::BTreeSet::new();
        if let Some((previous, _, _)) = self.latest_checkpoint_record(session_id)? {
            origins.extend(self.data_origins(session_id, &format!("checkpoint:{previous}"))?);
        }
        let mut statement = self.ps("SELECT meta FROM messages WHERE session_id=?1 AND seq<=?2 AND meta IS NOT NULL ORDER BY seq")?;
        let rows =
            statement.query_map(params![session_id, up_to_seq], |r| r.get::<_, String>(0))?;
        for row in rows {
            let meta: Value = serde_json::from_str(&row?).unwrap_or(Value::Null);
            let found: Vec<crate::provenance::Origin> =
                serde_json::from_value(meta["data_origins"].clone()).unwrap_or_default();
            for origin in found.into_iter().take(crate::provenance::MAX_ORIGINS) {
                if origins.len() < crate::provenance::MAX_ORIGINS {
                    origins.insert(origin);
                }
            }
        }
        for origin in origins {
            self.record_data_origin(session_id, &format!("checkpoint:{id}"), &origin)?;
        }
        self.ex(
            "INSERT INTO checkpoints(id,session_id,summary,up_to_seq,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![id, session_id, summary, up_to_seq, now()],
        )?;
        Ok(id)
    }
    pub fn latest_checkpoint(&self, session_id: &str) -> Result<Option<(String, i64)>> {
        Ok(self
            .latest_checkpoint_record(session_id)?
            .map(|(_, summary, up_to)| (summary, up_to)))
    }

    /// The immutable row ID identifies a summary generation. Transcript
    /// sequence numbers can be reused after editing or retrying a turn.
    pub(crate) fn latest_checkpoint_record(
        &self,
        session_id: &str,
    ) -> Result<Option<(String, String, i64)>> {
        Ok(self
            .conn
            .query_row(LATEST_CHECKPOINT_SQL, params![session_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?)
    }

    // --- Tools (SPEC §7, §8) ---

    pub(crate) fn tool_info(&self, id: &str) -> Result<Option<ToolInfo>> {
        Ok(self.tool_info_with_metrics(id)?.map(|(info, _)| info))
    }

    fn tool_info_with_metrics(&self, id: &str) -> Result<Option<(ToolInfo, ToolMetricsInfo)>> {
        let mut stmt = self.ps("SELECT * FROM tools WHERE id=?1")?;
        let mut rows = stmt.query_map(params![id], |r| {
            Ok((
                r.get::<_, String>("id")?,
                r.get::<_, String>("name")?,
                r.get::<_, String>("description")?,
                r.get::<_, i64>("retired")?,
                r.get::<_, i64>("current_version")?,
                r.get::<_, i64>("needs_attention")?,
                r.get::<_, String>("created_at")?,
                r.get::<_, String>("updated_at")?,
                r.get::<_, String>("title")?,
                r.get::<_, String>("tags")?,
                r.get::<_, i64>("user_pinned")?,
                r.get::<_, i64>("disabled")?,
            ))
        })?;
        let Some(row) = rows.next() else {
            return Ok(None);
        };
        let (
            id,
            name,
            description,
            retired,
            current_version,
            needs_attention,
            created_at,
            updated_at,
            title,
            tags,
            pinned,
            disabled,
        ) = row?;
        drop(rows);
        drop(stmt);
        let (capabilities, memory_mb, author) = self
            .conn
            .query_row(
                "SELECT capabilities, memory_mb, author FROM tool_versions WHERE tool_id=?1 AND version=?2",
                params![id, current_version],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .map(|(c, m, a)| {
                (
                    serde_json::from_str::<Vec<String>>(&c).unwrap_or_default(),
                    m as u32,
                    a,
                )
            })
            .unwrap_or_default();
        let (metrics, last_used_at) = self.tool_metrics_with_last_use(&id, None)?;
        let mut recent: Vec<char> = {
            let mut stmt = self.conn.prepare_cached(
                "SELECT status FROM invocations WHERE tool_id=?1 AND status IN ('success','failure')
                 ORDER BY created_at DESC, rowid DESC LIMIT 40",
            )?;
            let rows = stmt
                .query_map(params![id], |r| r.get::<_, String>(0))?
                .map(|s| s.map(|s| if s == "success" { 's' } else { 'f' }))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        recent.reverse();
        Ok(Some((
            ToolInfo {
                id,
                name,
                title,
                tags: serde_json::from_str(&tags).unwrap_or_default(),
                pinned: pinned != 0,
                disabled: disabled != 0,
                description: crate::descriptions::screen(&description).text,
                retired: retired != 0,
                current_version,
                capabilities,
                memory_mb,
                invocations: metrics.total,
                success_rate: metrics.success_rate,
                needs_attention: needs_attention != 0,
                created_at,
                updated_at,
                last_used_at,
                recent: recent.into_iter().collect(),
                author,
            },
            metrics,
        )))
    }

    /// Compare the reviewed generation while holding the very write boundary
    /// that commits its replacement; smoke checks happen before this boundary.
    pub(crate) fn with_current_tool<T>(
        &self,
        id: &str,
        expected: i64,
        action: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        self.transaction(|st| {
            let actual = st
                .get_tool_current(id)?
                .map(|(info, _)| info.current_version);
            if actual != Some(expected) {
                return Err(anyhow::Error::new(
                    crate::descriptions::DescriptionConflict { expected, actual },
                ));
            }
            action(st)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_tool_version(
        &self,
        name: &str,
        description: &str,
        input_schema: &str,
        output_schema: &str,
        code: &str,
        caps: &Capabilities,
        memory_mb: u32,
        author: &str,
    ) -> Result<(ToolInfo, i64)> {
        self.create_tool_version_with_schema_policy(
            name,
            description,
            input_schema,
            output_schema,
            code,
            caps,
            memory_mb,
            author,
            crate::tool_compatibility::SchemaWritePolicy::Agent {
                allow_breaking: false,
            },
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub fn create_tool_version_with_schema_policy(
        &self,
        name: &str,
        description: &str,
        input_schema: &str,
        output_schema: &str,
        code: &str,
        caps: &Capabilities,
        memory_mb: u32,
        author: &str,
        policy: crate::tool_compatibility::SchemaWritePolicy,
    ) -> Result<(ToolInfo, i64)> {
        self.create_tool_version_with_schema_report(
            name,
            description,
            input_schema,
            output_schema,
            code,
            caps,
            memory_mb,
            author,
            policy,
        )
        .map(|(info, version, _)| (info, version))
    }
    #[allow(clippy::too_many_arguments)]
    pub fn create_tool_version_with_schema_report(
        &self,
        name: &str,
        description: &str,
        input_schema: &str,
        output_schema: &str,
        code: &str,
        caps: &Capabilities,
        memory_mb: u32,
        author: &str,
        policy: crate::tool_compatibility::SchemaWritePolicy,
    ) -> Result<(ToolInfo, i64, crate::tool_compatibility::ToolSchemaReport)> {
        // Look-up and insert under one write lock: two connections (the
        // daemon and a CLI import) creating one name must serialise into
        // versions of one Tool, not race on the unique name (SPEC §16).
        self.transaction(|store| {
            store.create_tool_version_locked(
                name,
                description,
                input_schema,
                output_schema,
                code,
                caps,
                memory_mb,
                author,
                policy,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn create_tool_version_locked(
        &self,
        name: &str,
        description: &str,
        input_schema: &str,
        output_schema: &str,
        code: &str,
        caps: &Capabilities,
        memory_mb: u32,
        author: &str,
        policy: crate::tool_compatibility::SchemaWritePolicy,
    ) -> Result<(ToolInfo, i64, crate::tool_compatibility::ToolSchemaReport)> {
        let mut compatibility = self.schema_report_for_name(name, input_schema, output_schema)?;
        if matches!(
            policy,
            crate::tool_compatibility::SchemaWritePolicy::Agent {
                allow_breaking: false
            }
        ) && compatibility.requires_acknowledgement()
        {
            return Err(crate::tool_compatibility::SchemaChangeBlocked(compatibility).into());
        }
        let before = self
            .get_tool_by_name(name)?
            .map(|(info, _)| info.description);
        let screened = crate::descriptions::screen(description);
        let raw_description = description;
        let description = screened.text.as_str();
        let lower = name.to_lowercase();
        let existing: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT id, retired FROM tools WHERE name_lower=?1",
                params![lower],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok();
        let t = now();
        let (tool_id, version) = match existing {
            Some((_, 1)) => {
                return Err(anyhow::anyhow!(
                    "a retired tool named '{name}' exists; restore or purge it first"
                ));
            }
            Some((tid, _)) => {
                let v: i64 = self.conn.query_row(
                    "SELECT COALESCE(MAX(version),0)+1 FROM tool_versions WHERE tool_id=?1",
                    params![tid],
                    |r| r.get(0),
                )?;
                (tid, v)
            }
            None => {
                let tid = uuid::Uuid::new_v4().to_string();
                self.registry_ex(
                    "INSERT INTO tools(id,name,name_lower,description,current_version,created_at,updated_at) VALUES(?1,?2,?3,?4,0,?5,?5)",
                    params![tid, name, lower, description, t],
                )?;
                (tid, 1)
            }
        };
        self.registry_ex(
            "INSERT INTO tool_versions(id,tool_id,version,input_schema,output_schema,code,capabilities,memory_mb,author,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![uuid::Uuid::new_v4().to_string(), tool_id, version, input_schema, output_schema, code, serde_json::to_string(&caps.to_specs())?, memory_mb, author, t],
        )?;
        self.registry_ex(
            "UPDATE tools SET description=?2, current_version=?3, updated_at=?4 WHERE id=?1",
            params![tool_id, description, version, t],
        )?;
        if author != "builtin" {
            self.record_description_review(
                if author == "mcp" { "mcp" } else { "tool" },
                name,
                version,
                caps.mcp.first().map(String::as_str).unwrap_or(author),
                before.as_deref(),
                raw_description,
            )?;
        }
        compatibility.tool_id = tool_id.clone();
        Ok((
            self.tool_info(&tool_id)?.context("tool vanished")?,
            version,
            compatibility,
        ))
    }

    pub(crate) fn tool_info_by_name(&self, name: &str) -> Result<Option<ToolInfo>> {
        let id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM tools WHERE name_lower=?1",
                params![name.to_lowercase()],
                |r| r.get(0),
            )
            .optional()?;
        match id {
            Some(id) => self.tool_info(&id),
            None => Ok(None),
        }
    }

    pub fn get_tool_by_name(&self, name: &str) -> Result<Option<(ToolInfo, ToolVersionInfo)>> {
        let id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM tools WHERE name_lower=?1",
                params![name.to_lowercase()],
                |r| r.get(0),
            )
            .ok();
        match id {
            Some(id) => self.get_tool_current(&id),
            None => Ok(None),
        }
    }

    pub fn get_tool_current(&self, id: &str) -> Result<Option<(ToolInfo, ToolVersionInfo)>> {
        let Some(info) = self.tool_info(id)? else {
            return Ok(None);
        };
        let v = self.selected_tool_version(id, info.current_version)?;
        let Some(v) = v else {
            return Ok(None);
        };
        Ok(Some((info, v)))
    }

    pub fn list_tool_summaries(&self, include_retired: bool) -> Result<Vec<ToolSummary>> {
        self.registry_tool_summaries(include_retired)
            .map(|tools| tools.iter().map(ToolSummary::from).collect())
    }

    /// Retiring a changed MCP peer only needs the current bindings. Keep the
    /// summary's order and tolerant capability decoding, but not its schemas,
    /// descriptions or invocation totals. Collect before any retirement writes.
    pub(crate) fn active_mcp_tool_capabilities(&self) -> Result<Vec<(String, Vec<String>)>> {
        let mut stmt = self.ps("SELECT t.id,v.capabilities
             FROM tools t
             JOIN tool_versions v ON v.tool_id=t.id AND v.version=t.current_version
             WHERE t.retired=0 AND v.author='mcp'
             ORDER BY t.name_lower")?;
        let rows = stmt.query_map([], |r| {
            let capabilities = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            Ok((
                r.get(0)?,
                serde_json::from_str(&capabilities).unwrap_or_default(),
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Usage is deliberately not part of the structural search cache.
    /// The maintained rollup gives live ranking and warning data without
    /// walking Invocation history or invalidating the corpus on every call.
    pub(crate) fn tool_search_usage(&self) -> Result<crate::tools::SearchUsage> {
        let mut stmt =
            self.ps("SELECT tool_id, total, success, failure FROM tool_invocation_summary")?;
        let rows = stmt.query_map([], |r| {
            let success: i64 = r.get(2)?;
            let denom = success + r.get::<_, i64>(3)?;
            Ok((
                r.get(0)?,
                (
                    r.get(1)?,
                    (denom > 0).then(|| success as f64 / denom as f64),
                ),
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The same registry order and exclusions as the full duplicate report.
    /// Stream one current definition at a time, without per-Tool metrics,
    /// output schemas, old versions, or retaining any source in the index.
    pub(crate) fn tool_duplicate_signatures(&self) -> Result<Vec<crate::dupes::Signature>> {
        let mut stmt = self.ps("SELECT t.name, t.description, v.input_schema, v.code
             FROM tools t JOIN tool_versions v ON v.tool_id=t.id AND v.version=t.current_version
             WHERE t.retired=0 ORDER BY t.name_lower")?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let name: String = r.get(0)?;
            if !name.starts_with(crate::mcp::PREFIX) {
                out.push(crate::dupes::Signature::new(
                    &name,
                    &crate::descriptions::screen(&r.get::<_, String>(1)?).text,
                    &r.get::<_, String>(2)?,
                    &r.get::<_, String>(3)?,
                ));
            }
        }
        Ok(out)
    }

    pub(crate) fn registry_tool_summaries(
        &self,
        include_retired: bool,
    ) -> Result<Vec<RegistryToolSummary>> {
        let mut stmt = self.ps(
            "SELECT t.id,t.name,t.description,t.retired,t.current_version,t.needs_attention,
                    t.created_at,t.updated_at,t.title,t.tags,t.user_pinned,t.disabled,
                    v.capabilities,v.memory_mb,v.author,v.input_schema,
                    COALESCE(i.total,0),COALESCE(i.success,0),COALESCE(i.failure,0),
                    COALESCE(i.validation_failures,0),COALESCE(i.denied,0),
                    COALESCE(i.sessions,0),i.last_used_at,v.tool_id IS NOT NULL
             FROM tools t
             LEFT JOIN tool_versions v ON v.tool_id=t.id AND v.version=t.current_version
             LEFT JOIN tool_invocation_summary i ON i.tool_id=t.id
             WHERE (?1 OR t.retired=0)
             ORDER BY t.name_lower",
        )?;
        let rows = stmt.query_map([include_retired], |r| {
            let invocations = r.get::<_, i64>(16)?;
            let success = r.get::<_, i64>(17)?;
            let failure = r.get::<_, i64>(18)?;
            let denom = success + failure;
            Ok(RegistryToolSummary {
                id: r.get(0)?,
                name: r.get(1)?,
                description: crate::descriptions::screen(&r.get::<_, String>(2)?).text,
                retired: r.get::<_, i64>(3)? != 0,
                current_version: r.get(4)?,
                needs_attention: r.get::<_, i64>(5)? != 0,
                created_at: r.get(6)?,
                updated_at: r.get(7)?,
                title: r.get(8)?,
                tags: serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_default(),
                pinned: r.get::<_, i64>(10)? != 0,
                disabled: r.get::<_, i64>(11)? != 0,
                capabilities: serde_json::from_str(
                    &r.get::<_, Option<String>>(12)?.unwrap_or_default(),
                )
                .unwrap_or_default(),
                memory_mb: r.get::<_, Option<i64>>(13)?.unwrap_or_default() as u32,
                author: r.get::<_, Option<String>>(14)?.unwrap_or_default(),
                input_schema: r
                    .get::<_, Option<String>>(15)?
                    .unwrap_or_else(|| "{}".into()),
                has_current_version: r.get(23)?,
                invocations,
                success,
                failure,
                validation_failures: r.get(19)?,
                denied: r.get(20)?,
                sessions: r.get(21)?,
                success_rate: (denom > 0).then(|| success as f64 / denom as f64),
                last_used_at: r.get(22)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_tools(&self, include_retired: bool) -> Result<Vec<ToolInfo>> {
        self.list_tool_summaries(include_retired)
            .map(|tools| tools.into_iter().map(ToolInfo::from).collect())
    }

    fn module_row(r: &rusqlite::Row) -> rusqlite::Result<ModuleInfo> {
        Ok(ModuleInfo {
            id: r.get(0)?,
            name: r.get(1)?,
            description: crate::descriptions::screen(&r.get::<_, String>(2)?).text,
            current_version: r.get(3)?,
            retired: r.get::<_, i64>(4)? != 0,
            created_at: r.get(5)?,
            updated_at: r.get(6)?,
        })
    }

    fn module_info(&self, id: &str) -> Result<Option<ModuleInfo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id,name,description,current_version,retired,created_at,updated_at FROM modules WHERE id=?1",
                params![id],
                Self::module_row,
            )
            .ok())
    }

    pub fn create_module_version(
        &self,
        name: &str,
        description: &str,
        code: &str,
        author: &str,
    ) -> Result<(ModuleInfo, i64)> {
        self.transaction(|st| {
            st.create_module_version_locked(name, description, code, author, None)
        })
    }

    /// A recovery is never resolved by name. A new module may reuse the old name.
    pub(crate) fn module_for_recovery(&self, id: &str, expected: i64) -> Result<ModuleInfo> {
        let module = self.module_info(id)?.context("module not found")?;
        self.check_missing_module_source(&module, expected)?;
        Ok(module)
    }

    fn check_missing_module_source(&self, module: &ModuleInfo, expected: i64) -> Result<()> {
        anyhow::ensure!(!module.retired, "cannot recover a retired module");
        anyhow::ensure!(
            expected > 0
                && module.current_version == expected
                && self
                    .selected_module_version(&module.id, expected)?
                    .is_none(),
            "module changed or current source is present; reopen it and try again"
        );
        Ok(())
    }

    pub(crate) fn update_module_code(
        &self,
        edit: UserModuleEdit<'_>,
        code: &str,
    ) -> Result<(ModuleInfo, i64)> {
        self.transaction(|st| {
            let module = edit.target();
            st.create_module_version_locked(
                &module.name,
                &module.description,
                code,
                "user",
                Some(edit),
            )
        })
    }

    fn create_module_version_locked(
        &self,
        name: &str,
        description: &str,
        code: &str,
        author: &str,
        edit: Option<UserModuleEdit<'_>>,
    ) -> Result<(ModuleInfo, i64)> {
        let existing = self.module_info_by_name(name)?;
        if let Some(edit) = edit {
            anyhow::ensure!(
                existing
                    .as_ref()
                    .is_some_and(|info| info.id == edit.target().id),
                "module changed while validating; reopen it and try again"
            );
        }
        let before = existing.as_ref().map(|info| info.description.as_str());
        let screened = crate::descriptions::screen(description);
        let raw_description = description;
        let description = screened.text.as_str();
        let lower = name.to_lowercase();
        let t = now();
        let (module_id, version) = match existing.as_ref() {
            Some(info) if info.retired => {
                return Err(anyhow::anyhow!(
                    "a retired module named '{name}' exists; restore or purge it first"
                ))
            }
            Some(info) => {
                if let Some(UserModuleEdit::Recover(expected)) = edit {
                    // The smoke check ran outside the writer. Recheck the exact
                    // missing version under the same lock as the append.
                    anyhow::ensure!(!code.trim().is_empty(), "replacement source is required");
                    self.check_missing_module_source(info, expected.current_version)?;
                } else {
                    self.selected_module_version(&info.id, info.current_version)?
                        .context(
                            "current module source is missing; reopen the module to recover it",
                        )?;
                }
                let v: i64 = self.conn.query_row(
                    "SELECT MAX(COALESCE(MAX(version),0),?2)+1 FROM module_versions WHERE module_id=?1",
                    params![info.id, info.current_version],
                    |r| r.get(0),
                )?;
                (info.id.clone(), v)
            }
            None => {
                let mid = uuid::Uuid::new_v4().to_string();
                self.ex(
                    "INSERT INTO modules(id,name,name_lower,description,current_version,created_at,updated_at) VALUES(?1,?2,?3,?4,0,?5,?5)",
                    params![mid, name, lower, description, t],
                )?;
                (mid, 1)
            }
        };
        self.ex(
            "INSERT INTO module_versions(id,module_id,version,code,author,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![uuid::Uuid::new_v4().to_string(), module_id, version, code, author, t],
        )?;
        self.ex(
            "UPDATE modules SET description=?2, current_version=?3, updated_at=?4 WHERE id=?1",
            params![module_id, description, version, t],
        )?;
        self.record_description_review("module", name, version, author, before, raw_description)?;
        if let Some(UserModuleEdit::Recover(expected)) = edit {
            self.audit(
                "user",
                "module.recover",
                &format!(
                    "{name}: missing v{} replaced by v{version}",
                    expected.current_version
                ),
            )?;
        }
        Ok((
            self.module_info(&module_id)?.context("module vanished")?,
            version,
        ))
    }

    pub fn get_module_by_name(&self, name: &str) -> Result<Option<(ModuleInfo, String)>> {
        let id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM modules WHERE name_lower=?1",
                params![name.to_lowercase()],
                |r| r.get(0),
            )
            .ok();
        let Some(id) = id else { return Ok(None) };
        let Some(info) = self.module_info(&id)? else {
            return Ok(None);
        };
        let code: String = self.conn.query_row(
            "SELECT code FROM module_versions WHERE module_id=?1 AND version=?2",
            params![id, info.current_version],
            |r| r.get(0),
        )?;
        Ok(Some((info, code)))
    }

    /// Every version of a module as (version, code, author, created_at).
    pub fn module_versions(&self, module_id: &str) -> Result<Vec<(i64, String, String, String)>> {
        let mut stmt = self.ps(
            "SELECT version, code, author, created_at FROM module_versions WHERE module_id=?1 ORDER BY version",
        )?;
        let rows = stmt
            .query_map(params![module_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Agent read projection: all metadata, only the selected code body.
    /// Unrequested code is intentionally absent; selected code still decodes
    /// as required text, preserving its conversion failures.
    pub(crate) fn module_versions_for_read(
        &self,
        module_id: &str,
        selected: i64,
    ) -> Result<Vec<(i64, Option<String>, String, String)>> {
        let mut stmt = self.ps("SELECT version, CASE WHEN version=?2 THEN code ELSE NULL END, author, created_at FROM module_versions WHERE module_id=?1 ORDER BY version")?;
        let rows = stmt
            .query_map(params![module_id, selected], |row| {
                let version: i64 = row.get(0)?;
                let code = if version == selected {
                    Some(row.get::<_, String>(1)?)
                } else {
                    None
                };
                Ok((version, code, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Active Tools whose current code requires the module (by name).
    pub fn module_dependents(&self, name: &str) -> Result<Vec<String>> {
        let lower = name.to_lowercase();
        let patterns = ["requiremodule", "modules.load"]
            .map(|function| ["\"", "'", "`"].map(|q| format!("{function}({q}{lower}{q}")));
        Ok(self
            .scan_module_dependency_versions(false, |code| {
                let code = code.to_lowercase();
                patterns
                    .iter()
                    .flatten()
                    .any(|pattern| code.contains(pattern))
            })?
            .into_iter()
            .map(|(_, name, _)| name)
            .collect())
    }

    /// Saved Tool versions that require a module, sharing the inventory used
    /// by `module_dependents`.
    pub(crate) fn lifecycle_module_dependency_versions(
        &self,
        name: &str,
    ) -> Result<Vec<(String, String, i64)>> {
        let lower = name.to_lowercase();
        self.scan_module_dependency_versions(true, |code| {
            crate::tools::code_dependencies(code)
                .1
                .iter()
                .any(|module| module.to_lowercase() == lower)
        })
    }

    fn scan_module_dependency_versions(
        &self,
        include_history: bool,
        references_module: impl Fn(&str) -> bool,
    ) -> Result<Vec<(String, String, i64)>> {
        // Only lifecycle impact needs previous versions. Keep normal detail
        // reads on the current-version index and preserve the missing-row
        // error from their LEFT JOIN even for non-matching Tools.
        let mut stmt = self.ps(if include_history {
            "SELECT t.id, t.name, v.version, v.code
             FROM tools AS t
             JOIN tool_versions AS v ON v.tool_id=t.id
             ORDER BY t.name_lower, v.version"
        } else {
            "SELECT t.id, t.name, v.version, v.code
             FROM tools AS t
             LEFT JOIN tool_versions AS v ON v.tool_id=t.id AND v.version=t.current_version
             WHERE t.retired=0 ORDER BY t.name_lower"
        })?;
        let rows = stmt.query_map([], |row| {
            let version = row
                .get::<_, Option<i64>>(2)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let code = row
                .get::<_, Option<String>>(3)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                version,
                code,
            ))
        })?;
        rows.filter_map(|row| match row {
            Ok((id, tool, version, code)) if references_module(&code) => {
                Some(Ok((id, tool, version)))
            }
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
    }

    /// A module by id, or else by name.
    pub fn find_module(&self, id_or_name: &str) -> Result<Option<ModuleInfo>> {
        if let Some(m) = self.module_info(id_or_name)? {
            return Ok(Some(m));
        }
        self.module_info_by_name(id_or_name)
    }

    fn module_info_by_name(&self, name: &str) -> Result<Option<ModuleInfo>> {
        // Metadata lookup must not materialize the current source when the
        // caller asks for summaries or another version by name.
        Ok(self.conn.query_row(
            "SELECT id,name,description,current_version,retired,created_at,updated_at FROM modules WHERE name_lower=?1",
            [name.to_lowercase()],
            Self::module_row,
        ).optional()?)
    }

    /// Delete a module with all its versions.
    pub fn delete_module(&self, id: &str) -> Result<()> {
        self.transaction(|st| {
            st.ex(
                "DELETE FROM module_versions WHERE module_id=?1",
                params![id],
            )?;
            st.ex("DELETE FROM modules WHERE id=?1", params![id])?;
            Ok(())
        })
    }

    pub fn list_modules(&self) -> Result<Vec<ModuleInfo>> {
        let ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM modules ORDER BY name_lower")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let mut out = Vec::new();
        for id in ids {
            if let Some(info) = self.module_info(&id)? {
                out.push(info);
            }
        }
        Ok(out)
    }

    /// Current code of every live module, for the runtime's `requireModule`.
    /// Changes whenever any module is created, versioned, rolled back or
    /// retired: lets callers cache [`Store::list_module_code`].
    pub fn modules_fingerprint(&self) -> Result<String> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) || ':' || COALESCE(SUM(current_version),0) || ':' || COALESCE(SUM(retired),0) || ':' || COALESCE(MAX(updated_at),'') || ':' || (SELECT COUNT(*) FROM module_versions) FROM modules",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn list_module_code(&self) -> Result<Vec<(String, String)>> {
        Ok(self.module_code_snapshot(false)?.entries)
    }

    pub(crate) fn lifecycle_module_code(&self) -> Result<ModuleCodeSnapshot> {
        // Preserve known dependencies for inspection even after an interrupted deletion.
        self.module_code_snapshot(true)
    }

    fn module_code_snapshot(&self, allow_incomplete: bool) -> Result<ModuleCodeSnapshot> {
        let mut stmt = self.ps(
            "SELECT m.id,m.name,m.description,m.current_version,m.retired,m.created_at,m.updated_at,v.code
             FROM modules m LEFT JOIN module_versions v ON v.module_id=m.id AND v.version=m.current_version
             ORDER BY m.name_lower",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = ModuleCodeSnapshot::default();
        while let Some(row) = rows.next()? {
            // The former id-list read propagated id conversion failures, while
            // module_info skipped unreadable metadata. Keep those distinct.
            let _: String = row.get(0)?;
            let Ok(info) = Self::module_row(row) else {
                // A definitively retired row needs no current-source coverage.
                out.incomplete |= !matches!(row.get::<_, bool>(4), Ok(true));
                continue;
            };
            if info.retired {
                continue;
            }
            if matches!(row.get_ref(7)?, rusqlite::types::ValueRef::Null) {
                if allow_incomplete {
                    out.incomplete = true;
                    continue;
                }
                return Err(rusqlite::Error::QueryReturnedNoRows.into());
            }
            out.entries.push((info.name, row.get(7)?));
        }
        Ok(out)
    }

    fn proposal_row(r: &rusqlite::Row) -> rusqlite::Result<PromptProposalInfo> {
        Ok(PromptProposalInfo {
            id: r.get(0)?,
            kind: r.get(1)?,
            content: r.get(2)?,
            rationale: r.get(3)?,
            status: r.get(4)?,
            baseline_score: r.get(5)?,
            candidate_score: r.get(6)?,
            eval_total: r.get(7)?,
            est_tokens: r.get(8)?,
            created_at: r.get(9)?,
            applied_at: r.get(10)?,
        })
    }

    pub fn create_proposal(
        &self,
        kind: &str,
        content: &str,
        rationale: &str,
        est_tokens: i64,
    ) -> Result<PromptProposalInfo> {
        let id = uuid::Uuid::new_v4().to_string();
        self.ex(
            "INSERT INTO prompt_proposals(id,kind,content,rationale,status,est_tokens,created_at) VALUES(?1,?2,?3,?4,'proposed',?5,?6)",
            params![id, kind, content, rationale, est_tokens, now()],
        )?;
        self.get_proposal(&id)?.context("proposal vanished")
    }

    pub fn get_proposal(&self, id: &str) -> Result<Option<PromptProposalInfo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id,kind,content,rationale,status,baseline_score,candidate_score,eval_total,est_tokens,created_at,applied_at FROM prompt_proposals WHERE id=?1",
                params![id],
                Self::proposal_row,
            )
            .ok())
    }

    pub fn list_proposals(&self) -> Result<Vec<PromptProposalInfo>> {
        let mut stmt = self.ps(
            "SELECT id,kind,content,rationale,status,baseline_score,candidate_score,eval_total,est_tokens,created_at,applied_at FROM prompt_proposals ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], Self::proposal_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn applied_proposals(&self) -> Result<Vec<PromptProposalInfo>> {
        // Append guidance in application order. Legacy rows without an
        // application timestamp use their creation time and existing tie order.
        let mut stmt = self.ps(
            "SELECT id,kind,content,rationale,status,baseline_score,candidate_score,eval_total,est_tokens,created_at,applied_at FROM prompt_proposals WHERE status='applied' ORDER BY COALESCE(applied_at,created_at) ASC, rowid DESC",
        )?;
        let rows = stmt
            .query_map([], Self::proposal_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn update_proposal_eval(
        &self,
        id: &str,
        baseline: f64,
        candidate: f64,
        total: i64,
    ) -> Result<Option<PromptProposalInfo>> {
        self.ex(
            "UPDATE prompt_proposals SET status='measured', baseline_score=?2, candidate_score=?3, eval_total=?4 WHERE id=?1 AND status IN ('proposed','measured')",
            params![id, baseline, candidate, total],
        )?;
        self.get_proposal(id)
    }

    /// Status transitions: apply (only from measured), reject, roll back
    /// (only from applied). Returns the updated proposal if it applied.
    pub fn set_proposal_status(
        &self,
        id: &str,
        status: &str,
    ) -> Result<Option<PromptProposalInfo>> {
        let (from, applied) = match status {
            "applied" => ("status='measured'", true),
            "rejected" => ("status IN ('proposed','measured')", false),
            "rolled_back" => ("status='applied'", false),
            other => return Err(anyhow::anyhow!("unknown proposal status '{other}'")),
        };
        self.transaction(|st| {
            let changed = if applied {
                st.ex(
                    &format!("UPDATE prompt_proposals SET status='applied', applied_at=?2 WHERE id=?1 AND {from}"),
                    params![id, now()],
                )?
            } else {
                st.ex(
                    &format!("UPDATE prompt_proposals SET status=?2 WHERE id=?1 AND {from}"),
                    params![id, status],
                )?
            };
            if changed == 0 {
                return Ok(None);
            }
            let p = st.get_proposal(id)?;
            // A memory proposal lives in the memory store (SPEC §7.11).
            if let Some(p) = p.as_ref().filter(|p| p.kind == "memory") {
                match status {
                    "applied" => {
                        crate::memory::validate_len(
                            &p.content,
                            crate::memory::MAX_OPTIMISER_CHARS,
                        )?;
                        let dedup_key = crate::memory::dedup_key(&p.content);
                        let notes = {
                            let mut stmt = st
                                .conn
                                .prepare("SELECT text,enabled FROM memories WHERE scope='global'")?;
                            let rows = stmt.query_map([], |row| {
                                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                            })?;
                            rows.collect::<rusqlite::Result<Vec<_>>>()?
                        };
                        let matches_disabled = notes
                            .iter()
                            .any(|(text, enabled)| {
                                !enabled && crate::memory::dedup_key(text) == dedup_key
                            });
                        if matches_disabled {
                            anyhow::bail!(
                                "memory proposal matches an existing disabled note; enable or edit that note before applying the proposal"
                            );
                        }
                        let exists = notes
                            .iter()
                            .any(|(text, _)| crate::memory::dedup_key(text) == dedup_key);
                        if !exists {
                            let (m, created) =
                                st.add_memory(&p.content, "global", "optimiser", None)?;
                            if created {
                                st.ex(
                                    "UPDATE memories SET proposal_id=?2 WHERE id=?1",
                                    params![m.id, p.id],
                                )?;
                            }
                        }
                    }
                    "rolled_back" => {
                        let dedup_key = crate::memory::dedup_key(&p.content);
                        let applied_keys = {
                            let mut stmt = st.conn.prepare(
                                "SELECT content FROM prompt_proposals WHERE kind='memory' AND status='applied'",
                            )?;
                            let contents = stmt
                                .query_map([], |row| row.get::<_, String>(0))?
                                .collect::<rusqlite::Result<Vec<_>>>()?;
                            contents
                                .iter()
                                .map(|content| crate::memory::dedup_key(content))
                                .collect::<Vec<_>>()
                        };
                        let proposal_memories = {
                            let mut stmt = st.conn.prepare(
                                "SELECT m.id,m.text,p.content FROM memories m
                                 JOIN prompt_proposals p ON p.id=m.proposal_id
                                 WHERE m.scope='global' AND m.author='optimiser'
                                   AND m.proposal_id IS NOT NULL",
                            )?;
                            let rows = stmt.query_map([], |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, String>(2)?,
                                ))
                            })?;
                            rows.collect::<rusqlite::Result<Vec<_>>>()?
                        };
                        for (memory_id, text, owner_content) in proposal_memories {
                            let memory_key = crate::memory::dedup_key(&text);
                            if memory_key != dedup_key
                                || memory_key != crate::memory::dedup_key(&owner_content)
                                || applied_keys.iter().any(|key| key == &memory_key)
                            {
                                continue;
                            }
                            st.ex(
                                "DELETE FROM memories WHERE id=?1 AND scope='global' AND author='optimiser' AND proposal_id IS NOT NULL",
                                params![memory_id],
                            )?;
                        }
                    }
                    _ => {}
                }
            }
            Ok(p)
        })
    }

    /// Effective system prompt: frozen bootstrap + applied guidance
    /// proposals as versioned sections (first applied first). Memory proposals
    /// are in the memory store instead.
    pub fn effective_system_prompt(&self, base: &str) -> Result<String> {
        let applied: Vec<_> = self
            .applied_proposals()?
            .into_iter()
            .filter(|p| p.kind != "memory")
            .collect();
        let mut out = base.to_string();
        for (i, p) in applied.iter().enumerate() {
            out.push_str(&format!(
                "\n\nLearned guidance (v{}): {}",
                i + 1,
                p.content.trim()
            ));
        }
        Ok(out)
    }

    pub(crate) fn record_successful_step(
        &self,
        run_id: &str,
        model: &str,
        elapsed_ms: i64,
    ) -> Result<()> {
        self.transaction(|st| {
            st.bump_run_steps(run_id)?;
            st.record_model_outcome_locked(model, true, elapsed_ms)
        })
        .context("could not commit provider step accounting")
    }

    pub fn record_model_outcome(&self, model: &str, ok: bool, elapsed_ms: i64) -> Result<()> {
        self.transaction(|st| st.record_model_outcome_locked(model, ok, elapsed_ms))
    }

    fn record_model_outcome_locked(&self, model: &str, ok: bool, elapsed_ms: i64) -> Result<()> {
        if model.trim().is_empty() || model.eq_ignore_ascii_case("auto") {
            return Ok(());
        }
        self.ex(
            "INSERT INTO model_stats(model,successes,failures,total_ms,updated_at) VALUES(?1,?2,?3,?4,?5) \
             ON CONFLICT(model) DO UPDATE SET successes=successes+excluded.successes, failures=failures+excluded.failures, total_ms=total_ms+excluded.total_ms, updated_at=excluded.updated_at",
            params![
                model,
                if ok { 1 } else { 0 },
                if ok { 0 } else { 1 },
                elapsed_ms.max(0),
                now()
            ],
        )?;
        self.ex(
            "INSERT INTO model_events(model, ok, ms, created_at) VALUES(?1, ?2, ?3, ?4)",
            params![model, ok as i64, elapsed_ms.max(0), now()],
        )?;
        Ok(())
    }

    /// Model outcomes since `since` (from the event log, kept since v38).
    pub fn model_stats_since(&self, since: &str) -> Result<Vec<ModelStat>> {
        let mut stmt = self.ps("SELECT model, SUM(ok), SUM(ok=0), SUM(ms) FROM model_events
             WHERE created_at >= ?1 GROUP BY model ORDER BY model")?;
        let rows = stmt
            .query_map(params![since], |r| {
                Ok(ModelStat {
                    model: r.get(0)?,
                    successes: r.get(1)?,
                    failures: r.get(2)?,
                    total_ms: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Each Tool's calls and success rate since `since`: (tool id, calls,
    /// success rate over successes and failures).
    pub fn tool_metrics_since(&self, since: &str) -> Result<Vec<(String, i64, Option<f64>)>> {
        let mut stmt = self.ps(
            "SELECT tool_id, COUNT(*), SUM(status='success'), SUM(status='failure')
             FROM invocations WHERE created_at >= ?1 GROUP BY tool_id",
        )?;
        let rows = stmt
            .query_map(params![since], |r| {
                let (s, f): (i64, i64) = (r.get(2)?, r.get(3)?);
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    (s + f > 0).then(|| s as f64 / (s + f) as f64),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_model_stats(&self) -> Result<Vec<ModelStat>> {
        let mut stmt = self
            .conn
            .prepare("SELECT model,successes,failures,total_ms FROM model_stats ORDER BY model")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ModelStat {
                    model: r.get(0)?,
                    successes: r.get(1)?,
                    failures: r.get(2)?,
                    total_ms: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn tool_detail(&self, id: &str) -> Result<Option<formless_protocol::ToolDetail>> {
        self.tool_detail_for(id, RegistryVersions::All)
    }

    /// Select Tool source bodies at read time. An absent Tool returns
    /// None; an absent exact version leaves versions empty, never current.
    pub fn tool_detail_for(
        &self,
        id: &str,
        selection: RegistryVersions,
    ) -> Result<Option<formless_protocol::ToolDetail>> {
        let Some((tool, metrics)) = self.tool_info_with_metrics(id)? else {
            return Ok(None);
        };
        let versions = self.project_tool_versions(&tool, selection)?;
        let version_summaries = if matches!(
            selection,
            RegistryVersions::History | RegistryVersions::Summaries
        ) {
            self.tool_version_summaries(id)?
        } else {
            Vec::new()
        };
        let version_metrics = versions
            .iter()
            .map(|v| Ok((v.version, self.tool_metrics(id, Some(v.version))?)))
            .collect::<Result<Vec<_>>>()?;
        // A source inspector (including approval review) doesn't need to
        // read or transfer unrelated invocation input/output or reviews.
        if matches!(
            selection,
            RegistryVersions::Version(_) | RegistryVersions::Summaries
        ) {
            return Ok(Some(formless_protocol::ToolDetail {
                tool,
                versions,
                version_summaries,
                metrics,
                version_metrics,
                description_review: Default::default(),
                description_reviews: Vec::new(),
                optimiser_attempts: Vec::new(),
                approval: None,
                recent_calls: Vec::new(),
                attention: Vec::new(),
                example: None,
                listing_tokens: 0,
                uses: Vec::new(),
                modules: Vec::new(),
                used_by: Vec::new(),
            }));
        }
        let optimiser_attempts = self.list_attempts(id, 20)?;
        let approval =
            self.get_approval(id)?
                .map(|(caps, memory_mb)| formless_protocol::ApprovalGrant {
                    capabilities: caps.to_specs(),
                    memory_mb,
                });
        // Each field capped: a detail view, not the full record.
        let cap = |s: String| -> String {
            if s.len() <= 20_000 {
                return s;
            }
            let mut end = 20_000;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}… (cut)", &s[..end])
        };
        let recent_calls = {
            let mut stmt = self.ps(
                "SELECT id, version, session_id, status, input, output, error, duration_ms, created_at, served_models
                 FROM invocations WHERE tool_id=?1 ORDER BY created_at DESC, rowid DESC LIMIT 20",
            )?;
            let rows = stmt
                .query_map(params![id], |r| {
                    Ok(formless_protocol::ToolCallInfo {
                        id: r.get(0)?,
                        version: r.get(1)?,
                        session_id: r.get(2)?,
                        status: r.get(3)?,
                        input: cap(r.get(4)?),
                        output: cap(r.get(5)?),
                        error: cap(r.get(6)?),
                        duration_ms: r.get(7)?,
                        created_at: r.get(8)?,
                        served_models: serde_json::from_str(&r.get::<_, String>(9)?)
                            .unwrap_or_default(),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let attention =
            self.attention_reasons(&tool, &metrics, &optimiser_attempts, &recent_calls)?;
        let example = self.tool_example(id)?;
        Ok(Some(formless_protocol::ToolDetail {
            description_review: crate::descriptions::screen(&tool.description),
            description_reviews: self.description_reviews(Some("tool"), Some(&tool.name), 20)?,
            tool,
            versions,
            version_summaries,
            metrics,
            optimiser_attempts,
            version_metrics,
            approval,
            recent_calls,
            attention,
            example,
            listing_tokens: 0,
            uses: Vec::new(),
            modules: Vec::new(),
            used_by: Vec::new(),
        }))
    }

    /// The latest successful Invocation of a Tool, as its example call
    /// (inputs and outputs are redacted when recorded).
    pub fn tool_example(&self, id: &str) -> Result<Option<formless_protocol::ToolExample>> {
        use rusqlite::OptionalExtension;
        const MAX: usize = 4_000;
        let row = self
            .conn
            .query_row(
                "SELECT version, input, output, created_at FROM invocations
                 WHERE tool_id=?1 AND status='success'
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![id],
                |r| {
                    Ok(formless_protocol::ToolExample {
                        version: r.get(0)?,
                        input: r.get(1)?,
                        output: r.get(2)?,
                        created_at: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row.map(|mut ex| {
            for field in [&mut ex.input, &mut ex.output] {
                if field.len() > MAX {
                    let mut end = MAX;
                    while !field.is_char_boundary(end) {
                        end -= 1;
                    }
                    field.truncate(end);
                    field.push_str("… (cut)");
                }
            }
            ex
        }))
    }

    /// Why a Tool needs attention: the optimiser giving up (what sets the
    /// flag), and live signals: a low success rate, a failure streak, a
    /// spike of invalid inputs, or a recent rollback.
    fn attention_reasons(
        &self,
        tool: &ToolInfo,
        m: &ToolMetricsInfo,
        attempts: &[formless_protocol::OptimiserAttemptInfo],
        calls: &[formless_protocol::ToolCallInfo],
    ) -> Result<Vec<String>> {
        let mut out = Vec::new();
        if tool.needs_attention {
            let (_, consec) = self.get_opt_state(&tool.id)?;
            let last = attempts
                .iter()
                .find(|a| a.status == "discarded" || a.status == "failed")
                .map(|a| format!(" (last: {})", a.detail))
                .unwrap_or_default();
            out.push(format!(
                "the optimiser gave up after {consec} failed candidate fixes{last}"
            ));
        }
        if let Some(rate) = m.success_rate.filter(|r| *r < 0.5 && m.total >= 5) {
            out.push(format!(
                "only {:.0}% of {} calls succeed",
                rate * 100.0,
                m.total
            ));
        }
        let streak = tool.recent.chars().rev().take_while(|c| *c == 'f').count();
        if streak >= 3 {
            let error = calls
                .iter()
                .find(|c| c.status == "failure" && !c.error.is_empty())
                .map(|c| {
                    let e: String = c
                        .error
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(120)
                        .collect();
                    format!(": {e}")
                })
                .unwrap_or_default();
            out.push(format!("the last {streak} calls failed{error}"));
        }
        if m.total >= 5 && m.validation_failures * 5 >= m.total {
            out.push(format!(
                "{} of {} calls had invalid input (the schema may not match how the agent calls it)",
                m.validation_failures, m.total
            ));
        }
        let week_ago = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339();
        let rollback: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT detail, created_at FROM audit WHERE action='tool.rollback'
                 AND detail LIKE ?1 || ' v%' AND created_at >= ?2
                 ORDER BY created_at DESC LIMIT 1",
                params![tool.name, week_ago],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        if let Some((detail, at)) = rollback {
            let version = detail.rsplit(' ').next().unwrap_or_default();
            out.push(format!(
                "rolled back to {version} on {}",
                at.get(..10).unwrap_or(&at)
            ));
        }
        Ok(out)
    }

    /// Mark Tools as loaded into a Session's function list (SPEC §7.1).
    /// `source` is `found`, `created` or `filler` (the most-used Tools
    /// frozen in when the Session first listed a large registry).
    pub fn load_session_tools(
        &self,
        session_id: &str,
        tool_ids: &[String],
        source: &str,
    ) -> Result<()> {
        for id in tool_ids {
            self.ex(
                // Loading again revives a Tool the Session had unloaded.
                "INSERT INTO session_tools(session_id, tool_id, source, loaded_at) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(session_id, tool_id) DO UPDATE SET source=excluded.source, loaded_at=excluded.loaded_at, unload=0 \
                 WHERE session_tools.source='unloaded'",
                params![session_id, id, source, now()],
            )?;
        }
        Ok(())
    }

    /// Has this Session frozen its most-used filler Tools yet?
    /// Mark Tools to drop from a Session's listing at its next compaction.
    /// Returns how many were marked.
    pub fn request_unload(&self, session_id: &str, tool_ids: &[String]) -> Result<usize> {
        let mut n = 0;
        for id in tool_ids {
            self.ex(
                "INSERT OR IGNORE INTO session_tools(session_id, tool_id, source, loaded_at) VALUES (?1, ?2, 'called', ?3)",
                params![session_id, id, now()],
            )?;
            n += self.ex(
                "UPDATE session_tools SET unload=1 WHERE session_id=?1 AND tool_id=?2 AND source!='created'",
                params![session_id, id],
            )?;
        }
        Ok(n)
    }

    /// At a compaction: apply requested unloads, then keep at most
    /// `max_loaded` listed Tools (oldest found/filler/called first; a
    /// Session's own creations stay). Returns how many were unloaded.
    pub fn apply_unloads(&self, session_id: &str, max_loaded: usize) -> Result<usize> {
        let mut n = self.ex(
            "UPDATE session_tools SET source='unloaded', unload=0, pinned_def=NULL, pinned_version=NULL WHERE session_id=?1 AND unload=1",
            params![session_id],
        )?;
        let loaded: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM session_tools WHERE session_id=?1 AND source!='unloaded'",
            params![session_id],
            |r| r.get(0),
        )?;
        let excess = (loaded as usize).saturating_sub(max_loaded.max(1));
        if excess > 0 {
            n += self.ex(
                "UPDATE session_tools SET source='unloaded', pinned_def=NULL, pinned_version=NULL WHERE rowid IN (
                   SELECT rowid FROM session_tools WHERE session_id=?1 AND source NOT IN ('unloaded','created')
                   ORDER BY loaded_at LIMIT ?2)",
                params![session_id, excess as i64],
            )?;
        }
        Ok(n)
    }

    /// Forget the frozen most-used "filler" picks, so the next listing
    /// chooses them again from current usage (called at compaction).
    pub fn reset_filler(&self, session_id: &str) -> Result<()> {
        self.ex(
            "DELETE FROM session_tools WHERE session_id=?1 AND source='filler'",
            params![session_id],
        )?;
        Ok(())
    }

    pub fn session_has_filler(&self, session_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_tools WHERE session_id=?1 AND source='filler')",
            params![session_id],
            |r| r.get(0),
        )?)
    }

    /// Tools a Session has loaded: found or created there, or called there.
    /// The system prompt a Session runs with (snapshot), if taken yet.
    pub fn session_system_prompt(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT system_prompt FROM sessions WHERE id=?1",
                params![session_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten())
    }

    pub fn set_session_system_prompt(&self, session_id: &str, prompt: &str) -> Result<()> {
        self.ex(
            "UPDATE sessions SET system_prompt=?2 WHERE id=?1",
            params![session_id, prompt],
        )?;
        Ok(())
    }

    /// (version, definition JSON) a Session listed for a Tool, if pinned.
    pub fn pinned_definition(
        &self,
        session_id: &str,
        tool_id: &str,
    ) -> Result<Option<(i64, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT pinned_version, pinned_def FROM session_tools WHERE session_id=?1 AND tool_id=?2 AND pinned_def IS NOT NULL",
                params![session_id, tool_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok())
    }

    /// Per-listing active snapshots for only the shown IDs. Decode errors in
    /// an individual pin remain missing, like pinned_definition. SQL/iteration
    /// errors propagate so the caller can retain the legacy per-Tool path.
    pub(crate) fn pinned_definitions_for(
        &self,
        session_id: &str,
        tool_ids: &[&str],
    ) -> Result<std::collections::HashMap<String, (i64, String)>> {
        let mut pins = std::collections::HashMap::new();
        // Stay below SQLite's conservative parameter limit; no query for [].
        for chunk in tool_ids.chunks(128) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT tool_id, pinned_version, pinned_def FROM session_tools
                 WHERE session_id=? AND tool_id IN ({placeholders}) AND pinned_def IS NOT NULL"
            );
            let mut stmt = self.ps(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(
                    std::iter::once(session_id).chain(chunk.iter().copied()),
                ),
                |row| {
                    let id: String = row.get(0)?;
                    let pin = row
                        .get::<_, i64>(1)
                        .and_then(|version| {
                            row.get::<_, String>(2)
                                .map(|definition| (version, definition))
                        })
                        .ok();
                    Ok((id, pin))
                },
            )?;
            for row in rows {
                let (id, pin) = row?;
                if let Some(pin) = pin {
                    pins.insert(id, pin);
                }
            }
        }
        Ok(pins)
    }

    /// Pinned definitions of a Session's Tools that are no longer active
    /// (retired, e.g. an MCP server dropped them), as (tool id, definition).
    pub fn pinned_inactive(&self, session_id: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.ps(
            "SELECT st.tool_id, st.pinned_def FROM session_tools st JOIN tools t ON t.id = st.tool_id
             WHERE st.session_id=?1 AND st.pinned_def IS NOT NULL AND st.source!='unloaded' AND (t.retired=1 OR t.disabled=1)",
        )?;
        let rows = stmt
            .query_map(params![session_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn pin_definition(
        &self,
        session_id: &str,
        tool_id: &str,
        version: i64,
        def: &str,
    ) -> Result<()> {
        self.ex(
            "INSERT OR IGNORE INTO session_tools(session_id, tool_id, source, loaded_at) VALUES (?1, ?2, 'called', ?3)",
            params![session_id, tool_id, now()],
        )?;
        self.ex(
            "UPDATE session_tools SET pinned_version=?3, pinned_def=?4 WHERE session_id=?1 AND tool_id=?2",
            params![session_id, tool_id, version, def],
        )?;
        Ok(())
    }

    /// Pin refresh needs only an already selected Tool's display label.
    /// Don't reload its source, metrics or recent history to compare versions.
    pub(crate) fn tool_pin_label(&self, id: &str) -> Result<Option<(String, i64)>> {
        Ok(self
            .ps("SELECT name, current_version FROM tools WHERE id=?1")?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    }

    /// Drop pins so the next listing shows current definitions: the given
    /// Tools, or all of the Session's (`None`). Returns (tool id, version
    /// that was pinned) for each dropped pin.
    pub fn unpin_definitions(
        &self,
        session_id: &str,
        tool_ids: Option<&[String]>,
    ) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.ps(
            "SELECT tool_id, pinned_version FROM session_tools WHERE session_id=?1 AND pinned_def IS NOT NULL",
        )?;
        let pinned: Vec<(String, i64)> = stmt
            .query_map(params![session_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let dropped: Vec<(String, i64)> = pinned
            .into_iter()
            .filter(|(id, _)| tool_ids.is_none_or(|ids| ids.contains(id)))
            .collect();
        for (id, _) in &dropped {
            self.ex(
                "UPDATE session_tools SET pinned_version=NULL, pinned_def=NULL WHERE session_id=?1 AND tool_id=?2",
                params![session_id, id],
            )?;
        }
        Ok(dropped)
    }

    pub fn session_tool_ids(&self, session_id: &str) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self.ps(
            "SELECT tool_id FROM session_tools WHERE session_id=?1 AND source!='unloaded'
             UNION SELECT DISTINCT tool_id FROM invocations WHERE session_id=?1
               AND tool_id NOT IN (SELECT tool_id FROM session_tools WHERE session_id=?1 AND source='unloaded')",
        )?;
        let rows = stmt
            .query_map(params![session_id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Most recent failed Invocations of a Tool: (version, tag, input, error).
    pub fn recent_failures(
        &self,
        tool_id: &str,
        limit: usize,
    ) -> Result<Vec<(i64, String, String, String)>> {
        let mut stmt =
            self.ps("SELECT version, tag, input, error FROM invocations
             WHERE tool_id=?1 AND status='failure' ORDER BY created_at DESC, rowid DESC LIMIT ?2")?;
        let rows = stmt
            .query_map(params![tool_id, limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// A Tool's human title (SPEC §7.2); empty clears it.
    pub fn set_tool_title(&self, id: &str, title: &str) -> Result<Option<ToolInfo>> {
        self.registry_ex("UPDATE tools SET title=?2 WHERE id=?1", params![id, title])?;
        self.tool_info(id)
    }

    /// Switch a Tool off or on for the agent (SPEC §7.2).
    pub fn set_tool_disabled(&self, id: &str, disabled: bool) -> Result<Option<ToolInfo>> {
        self.registry_ex(
            "UPDATE tools SET disabled=?2 WHERE id=?1",
            params![id, disabled as i64],
        )?;
        self.tool_info(id)
    }

    /// Pin a Tool for the agent, or unpin it (SPEC §7.1).
    pub fn set_tool_pinned(&self, id: &str, pinned: bool) -> Result<Option<ToolInfo>> {
        self.registry_ex(
            "UPDATE tools SET user_pinned=?2 WHERE id=?1",
            params![id, pinned as i64],
        )?;
        self.tool_info(id)
    }

    /// A Tool's tags (SPEC §7.2), already normalised.
    pub fn set_tool_tags(&self, id: &str, tags: &[String]) -> Result<Option<ToolInfo>> {
        self.registry_ex(
            "UPDATE tools SET tags=?2 WHERE id=?1",
            params![id, serde_json::to_string(tags)?],
        )?;
        self.tool_info(id)
    }

    pub fn set_tool_retired(&self, id: &str, retired: bool) -> Result<Option<ToolInfo>> {
        self.registry_ex(
            "UPDATE tools SET retired=?2, updated_at=?3 WHERE id=?1",
            params![id, retired as i64, now()],
        )?;
        self.tool_info(id)
    }

    pub fn kv_get(&self, namespace: &str, key: &str) -> Result<Option<Value>> {
        let text: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM tool_kv WHERE namespace=?1 AND key=?2",
                params![namespace, key],
                |r| r.get(0),
            )
            .ok();
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
    }

    /// Store a JSON value, within the size caps.
    pub fn kv_set(&self, namespace: &str, key: &str, value: &Value) -> Result<()> {
        self.kv_set_with_profile_limit(
            namespace,
            key,
            value,
            crate::config::DEFAULT_MAX_STORE_PROFILE_BYTES,
        )
    }

    pub(crate) fn kv_set_with_profile_limit(
        &self,
        namespace: &str,
        key: &str,
        value: &Value,
        limit_bytes: u64,
    ) -> Result<()> {
        if key.is_empty() || key.len() > 256 {
            anyhow::bail!("store keys must be 1-256 UTF-8 bytes");
        }
        let text = value.to_string();
        if text.len() > KV_MAX_VALUE {
            anyhow::bail!("store value is larger than {} KiB", KV_MAX_VALUE / 1024);
        }
        let new_bytes = (text.len() + key.len()) as i64;
        // Keep admission and the write under the same SQLite writer lock.
        self.transaction(|st| {
            let used: i64 = st.ps(
                "SELECT COALESCE(SUM(formless_utf8_bytes(value)+formless_utf8_bytes(key)),0)
                 FROM tool_kv WHERE namespace=?1 AND key!=?2",
            )?.query_row(params![namespace, key], |r| r.get(0))?;
            if used + new_bytes > KV_MAX_NAMESPACE {
                anyhow::bail!(
                    "store namespace is full ({} MiB); delete keys first",
                    KV_MAX_NAMESPACE / 1024 / 1024
                );
            }
            // Tool data has its own budget so filling it cannot block harness
            // bookkeeping such as saving a registry Undo receipt.
            if !namespace.starts_with("harness:") {
                let used: i64 = st.ps(
                    "SELECT bytes - COALESCE((
                       SELECT formless_utf8_bytes(namespace)+formless_utf8_bytes(key)+formless_utf8_bytes(value)
                       FROM tool_kv WHERE namespace=?1 AND key=?2
                     ),0) FROM tool_store_profile_usage WHERE singleton=1",
                )?.query_row(params![namespace, key], |r| r.get(0))?;
                let projected = u64::try_from(used)? + new_bytes as u64 + namespace.len() as u64;
                if projected > limit_bytes {
                    anyhow::bail!("profile Tool store is full ({limit_bytes} bytes, tools.max_store_profile_bytes); delete keys first");
                }
            }
            st.ex(
                "INSERT INTO tool_kv(namespace,key,value,updated_at) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(namespace,key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                params![namespace, key, text, now()],
            )?;
            Ok(())
        })
    }

    /// Logical Tool payload bytes, orphaned shared namespace count and bytes.
    pub(crate) fn tool_store_usage(&self) -> Result<(i64, usize, i64)> {
        self.read_transaction(|st| {
            let mut specs = st.ps(
                "SELECT DISTINCT cap.value FROM tool_versions v,
                 json_each(CASE WHEN json_valid(v.capabilities) THEN v.capabilities ELSE '[]' END) cap
                 WHERE cap.type='text'",
            )?;
            let declared: std::collections::HashSet<String> = specs
                .query_map([], |row| row.get::<_, String>(0))?
                .filter_map(|row| match row {
                    Ok(spec) => spec.trim().strip_prefix("store:").map(|ns| Ok(ns.to_owned())),
                    Err(error) => Some(Err(error)),
                })
                .collect::<rusqlite::Result<_>>()?;

            let mut usage = st.ps(
                "SELECT namespace, SUM(formless_utf8_bytes(namespace)+formless_utf8_bytes(key)+formless_utf8_bytes(value))
                 FROM tool_kv WHERE namespace NOT GLOB 'harness:*'
                 GROUP BY namespace",
            )?;
            let mut rows = usage.query([])?;
            let (mut total_bytes, mut orphaned_count, mut orphaned_bytes) = (0, 0, 0);
            while let Some(row) = rows.next()? {
                let namespace: String = row.get(0)?;
                let bytes: i64 = row.get(1)?;
                total_bytes += bytes;
                if namespace
                    .strip_prefix("shared:")
                    .is_some_and(|shared| !declared.contains(shared))
                {
                    orphaned_count += 1;
                    orphaned_bytes += bytes;
                }
            }
            Ok((total_bytes, orphaned_count, orphaned_bytes))
        })
    }

    pub fn kv_delete(&self, namespace: &str, key: &str) -> Result<bool> {
        Ok(self.ex(
            "DELETE FROM tool_kv WHERE namespace=?1 AND key=?2",
            params![namespace, key],
        )? > 0)
    }

    pub fn kv_contains(&self, namespace: &str, key: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tool_kv WHERE namespace=?1 AND key=?2)",
            params![namespace, key],
            |row| row.get(0),
        )?)
    }

    /// Keys under the prefix, sorted (at most 1,000).
    pub fn kv_list(&self, namespace: &str, prefix: &str) -> Result<Vec<String>> {
        self.kv_list_page(namespace, prefix, None)
    }

    pub(crate) fn kv_list_page(
        &self,
        namespace: &str,
        prefix: &str,
        after: Option<&str>,
    ) -> Result<Vec<String>> {
        let sql = if after.is_some() {
            "SELECT key FROM tool_kv WHERE namespace=?1 AND key>?3 AND substr(key,1,length(?2))=?2 ORDER BY key LIMIT 1000"
        } else {
            "SELECT key FROM tool_kv WHERE namespace=?1 AND substr(key,1,length(?2))=?2 ORDER BY key LIMIT 1000"
        };
        let mut stmt = self.ps(sql)?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter([namespace, prefix].into_iter().chain(after)),
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Invocation edges with the caller version that produced the nested call.
    pub fn lifecycle_nested_invocation_edges(&self) -> Result<Vec<(String, i64, String)>> {
        let mut stmt = self.ps(
            "SELECT DISTINCT parent.tool_id, parent.version, child.tool_id FROM invocations child
             JOIN invocations parent ON parent.id=child.parent_id
             ORDER BY parent.tool_id, parent.version, child.tool_id",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Recent Invocation counts, grouped by Tool id.
    pub fn lifecycle_invocation_counts(&self, since: &str) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.ps(
            "SELECT tool_id, COUNT(*) FROM invocations WHERE created_at>=?1 GROUP BY tool_id",
        )?;
        let rows = stmt.query_map([since], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Loaded/pinned Tool rows across Sessions for lifecycle impact previews.
    pub fn lifecycle_session_tools(
        &self,
    ) -> Result<Vec<(String, String, String, String, bool, bool)>> {
        let mut stmt = self.ps("WITH membership AS (
                 SELECT session_id, tool_id FROM session_tools
                 UNION SELECT session_id, tool_id FROM invocations WHERE session_id IS NOT NULL
             )
             SELECT s.id, s.name, t.id, t.name,
                    COALESCE(st.source!='unloaded', 1),
                    st.pinned_def IS NOT NULL OR COALESCE(st.source='pinned', 0) OR t.user_pinned!=0
             FROM membership m
             JOIN sessions s ON s.id=m.session_id
             JOIN tools t ON t.id=m.tool_id
             LEFT JOIN session_tools st ON st.session_id=m.session_id AND st.tool_id=m.tool_id
             WHERE s.deleted_at IS NULL
             ORDER BY s.name COLLATE NOCASE, s.id, t.name_lower")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Aggregate Tool store metadata without reading or returning values.
    pub fn lifecycle_store_namespaces(&self) -> Result<Vec<(String, i64, i64)>> {
        let mut stmt = self.ps("SELECT namespace, COUNT(*),
                    COALESCE(SUM(length(CAST(key AS BLOB))+length(CAST(value AS BLOB))),0)
             FROM tool_kv GROUP BY namespace ORDER BY namespace")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every version of a Tool, oldest first, for lifecycle dependency previews.
    pub fn lifecycle_tool_version_code(&self, id: &str) -> Result<Vec<(i64, String)>> {
        let mut stmt =
            self.ps("SELECT version, code FROM tool_versions WHERE tool_id=?1 ORDER BY version")?;
        let rows = stmt.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn purge_tool(&self, id: &str) -> Result<bool> {
        // The Tool's own store goes with it.
        self.ex(
            "DELETE FROM tool_kv WHERE namespace=?1",
            params![format!("tool:{id}")],
        )?;
        Ok(self.registry_ex("DELETE FROM tools WHERE id=?1", params![id])? > 0)
    }

    pub fn rollback_tool(&self, id: &str, version: i64) -> Result<Option<ToolInfo>> {
        let exists: bool = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM tool_versions WHERE tool_id=?1 AND version=?2",
                params![id, version],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if !exists {
            return Ok(None);
        }
        self.registry_ex(
            "UPDATE tools SET current_version=?2, updated_at=?3 WHERE id=?1",
            params![id, version, now()],
        )?;
        self.tool_info(id)
    }

    /// Create a `running` invocation row at execution start so a daemon
    /// crash can mark it interrupted (SPEC §9.5). Returns invocation id.
    pub fn start_invocation(
        &self,
        tool_id: &str,
        version: i64,
        session_id: Option<&str>,
        run_id: Option<&str>,
        parent_id: Option<&str>,
        input: &str,
    ) -> Result<String> {
        self.start_invocation_with_id(
            &uuid::Uuid::new_v4().to_string(),
            tool_id,
            version,
            session_id,
            run_id,
            parent_id,
            input,
        )
    }

    /// The daemon allocates identity before a threshold-zero pending handoff, so
    /// lifecycle events and the eventual running row use the same unique ID.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_invocation_with_id(
        &self,
        id: &str,
        tool_id: &str,
        version: i64,
        session_id: Option<&str>,
        run_id: Option<&str>,
        parent_id: Option<&str>,
        input: &str,
    ) -> Result<String> {
        uuid::Uuid::parse_str(id)?;
        let tx = self.conn.unchecked_transaction()?;
        if let Some(run) = run_id {
            let _ = tx.execute(
                "UPDATE invocations SET retried=1 WHERE rowid=(SELECT MAX(rowid) FROM invocations WHERE tool_id=?1 AND run_id=?2 AND status='success')",
                params![tool_id, run],
            );
        }
        tx.execute(
            "INSERT INTO invocations(id,tool_id,version,session_id,run_id,parent_id,status,tag,input,output,error,duration_ms,created_at) VALUES(?1,?2,?3,?4,?5,?6,'running','',?7,'','',0,?8)",
            params![id, tool_id, version, session_id, run_id, parent_id, input, now()],
        )?;
        tx.commit()?;
        Ok(id.to_owned())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_invocation(
        &self,
        id: &str,
        tool_id: &str,
        status: &str,
        tag: &str,
        output: &str,
        error: &str,
        duration_ms: i64,
        retention: usize,
    ) -> Result<()> {
        // Stored text goes through the one secret scanner (#709).
        let (output, error) = (
            crate::secrets::redact(output).0,
            crate::secrets::redact(error).0,
        );
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE invocations SET status=?2, tag=?3, output=?4, error=?5, duration_ms=?6 WHERE id=?1",
            params![id, status, tag, output, error, duration_ms],
        )?;
        prune_invocations(&tx, tool_id, retention)?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_invocation_tag(&self, id: &str, tag: &str) -> Result<()> {
        self.ex(
            "UPDATE invocations SET tag=?2 WHERE id=?1",
            params![id, tag],
        )?;
        Ok(())
    }

    pub fn invocation_status(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT status FROM invocations WHERE id=?1",
                params![id],
                |r| r.get::<_, String>(0),
            )
            .ok())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_invocation(
        &self,
        tool_id: &str,
        version: i64,
        session_id: Option<&str>,
        run_id: Option<&str>,
        parent_id: Option<&str>,
        status: &str,
        tag: &str,
        input: &str,
        output: &str,
        error: &str,
        duration_ms: i64,
        retention: usize,
    ) -> Result<String> {
        // Retry signal (SPEC §8.1): a new invocation of the same Tool in the
        // same Run immediately after a success marks that success retried.
        let tx = self.conn.unchecked_transaction()?;
        if let Some(run) = run_id {
            let _ = tx.execute(
                "UPDATE invocations SET retried=1 WHERE rowid=(SELECT MAX(rowid) FROM invocations WHERE tool_id=?1 AND run_id=?2 AND status='success')",
                params![tool_id, run],
            );
        }
        let id = uuid::Uuid::new_v4().to_string();
        // Stored text goes through the one secret scanner (#709).
        let (input, output, error) = (
            crate::secrets::redact(input).0,
            crate::secrets::redact(output).0,
            crate::secrets::redact(error).0,
        );
        tx.execute(
            "INSERT INTO invocations(id,tool_id,version,session_id,run_id,parent_id,status,tag,input,output,error,duration_ms,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![id, tool_id, version, session_id, run_id, parent_id, status, tag, input, output, error, duration_ms, now()],
        )?;
        prune_invocations(&tx, tool_id, retention)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn tool_metrics(&self, tool_id: &str, version: Option<i64>) -> Result<ToolMetricsInfo> {
        self.tool_metrics_with_last_use(tool_id, version)
            .map(|(metrics, _)| metrics)
    }

    fn tool_metrics_with_last_use(
        &self,
        tool_id: &str,
        version: Option<i64>,
    ) -> Result<(ToolMetricsInfo, Option<String>)> {
        // Reuse the existing per-Tool counts scan instead of making an extra
        // query for every Tool in a list. Match tool_last_used's retained MAX.
        let (total, success, failure, denied, cancelled, validation, retried, last_used_at) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(status='success'),0), COALESCE(SUM(status='failure'),0),
                    COALESCE(SUM(status='denied'),0), COALESCE(SUM(status='cancelled'),0),
                    COALESCE(SUM(tag='validation'),0), COALESCE(SUM(retried),0), MAX(created_at)
             FROM invocations WHERE tool_id=?1 AND (?2 IS NULL OR version=?2)",
            params![tool_id, version],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get::<_, i64>(6)?, r.get::<_, Option<String>>(7)?)),
        )?;
        // Cost per Success (§8.1 metric 3): everything spent, failures
        // included, over the successes it bought.
        let (all_ms, all_tokens): (i64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(duration_ms),0), COALESCE(SUM(tokens),0) FROM invocations WHERE tool_id=?1 AND (?2 IS NULL OR version=?2)",
            params![tool_id, version],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let per_success = |v: i64| (success > 0).then(|| v as f64 / success as f64);
        // The Tool's own model use, per call (§10.4).
        let (model_tokens, model_cost, unpriced): (i64, f64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(model_tokens),0), COALESCE(SUM(model_cost),0), COALESCE(MAX(model_unpriced),0) \
             FROM invocations WHERE tool_id=?1 AND (?2 IS NULL OR version=?2)",
            params![tool_id, version],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let model_used = model_tokens > 0 && total > 0;
        let mut durations: Vec<i64> = {
            let mut stmt = self.ps("SELECT duration_ms FROM invocations WHERE tool_id=?1 AND (?2 IS NULL OR version=?2) AND status='success' ORDER BY duration_ms")?;
            let rows = stmt
                .query_map(params![tool_id, version], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        durations.sort_unstable();
        let pct = |p: f64| -> Option<f64> {
            if durations.is_empty() {
                None
            } else {
                let idx = ((durations.len() as f64 - 1.0) * p).round() as usize;
                Some(durations[idx] as f64)
            }
        };
        let sessions: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT session_id) FROM invocations WHERE tool_id=?1 AND (?2 IS NULL OR version=?2)",
            params![tool_id, version],
            |r| r.get(0),
        )?;
        let denom = success + failure;
        let metrics = ToolMetricsInfo {
            total,
            success,
            failure,
            denied,
            cancelled,
            validation_failures: validation,
            success_rate: if denom > 0 {
                Some(success as f64 / denom as f64)
            } else {
                None
            },
            retry_rate: if success > 0 {
                Some(retried as f64 / success as f64)
            } else {
                None
            },
            p50_ms: pct(0.50),
            p95_ms: pct(0.95),
            sessions,
            ms_per_success: per_success(all_ms),
            tokens_per_success: per_success(all_tokens),
            model_tokens_per_call: model_used.then(|| model_tokens as f64 / total as f64),
            model_cost_per_call: (model_used && unpriced == 0).then(|| model_cost / total as f64),
        };
        Ok((metrics, last_used_at))
    }

    /// Remove one Capability spec from a Tool's grant (or the whole grant
    /// with `None`). Returns whether anything was revoked.
    pub fn revoke_approval(&self, tool_id: &str, spec: Option<&str>) -> Result<bool> {
        let Some(spec) = spec else {
            return Ok(self
                .conn
                .execute("DELETE FROM approvals WHERE tool_id=?1", params![tool_id])?
                > 0);
        };
        let Some((caps, mem)) = self.get_approval(tool_id)? else {
            return Ok(false);
        };
        let specs = caps.to_specs();
        if !specs.iter().any(|s| s == spec) {
            return Ok(false);
        }
        let rest: Vec<String> = specs.into_iter().filter(|s| s != spec).collect();
        if rest.is_empty() {
            self.conn
                .execute("DELETE FROM approvals WHERE tool_id=?1", params![tool_id])?;
        } else {
            let caps = Capabilities::parse(&rest).map_err(|e| anyhow::anyhow!(e))?;
            self.set_approval(tool_id, &caps, mem)?;
        }
        Ok(true)
    }

    pub fn get_approval(&self, tool_id: &str) -> Result<Option<(Capabilities, u32)>> {
        let row = self.conn.query_row(
            "SELECT capabilities, memory_mb FROM approvals WHERE tool_id=?1",
            params![tool_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        );
        match row {
            Ok((specs, mem)) => {
                let specs: Vec<String> = serde_json::from_str(&specs).unwrap_or_default();
                Ok(Some((
                    Capabilities::parse(&specs).unwrap_or_default(),
                    mem as u32,
                )))
            }
            Err(_) => Ok(None),
        }
    }

    /// Store a grant and the client that answered it.
    pub fn set_approval_by(
        &self,
        tool_id: &str,
        caps: &Capabilities,
        memory_mb: u32,
        by: &str,
    ) -> Result<()> {
        self.set_approval(tool_id, caps, memory_mb)?;
        self.ex(
            "UPDATE approvals SET granted_by=?2 WHERE tool_id=?1",
            params![tool_id, by],
        )?;
        Ok(())
    }

    /// Every stored grant: (tool id, tool name, Capabilities, approved at,
    /// granted by, last Invocation).
    #[allow(clippy::type_complexity)]
    pub fn list_approvals(
        &self,
    ) -> Result<Vec<(String, String, Vec<String>, String, String, Option<String>)>> {
        let mut stmt = self.ps(
            "SELECT a.tool_id, t.name, a.capabilities, a.approved_at, a.granted_by,
                    (SELECT MAX(created_at) FROM invocations i WHERE i.tool_id=a.tool_id)
             FROM approvals a JOIN tools t ON t.id=a.tool_id ORDER BY t.name_lower",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    serde_json::from_str::<Vec<String>>(&r.get::<_, String>(2)?)
                        .unwrap_or_default(),
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// A Tool's latest Invocation time.
    pub fn tool_last_invocation(&self, tool_id: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row(
            "SELECT MAX(created_at) FROM invocations WHERE tool_id=?1",
            params![tool_id],
            |r| r.get(0),
        )?)
    }

    /// Store a grant for the Tool's current version: it holds only while
    /// that code runs (#704).
    pub fn set_approval(&self, tool_id: &str, caps: &Capabilities, memory_mb: u32) -> Result<()> {
        let current = self.get_tool_current(tool_id)?;
        if current.is_none() && self.tool_info(tool_id)?.is_some() {
            return Err(anyhow!("Tool '{tool_id}' has no current version"));
        }
        let hash = current.map(|(_, v)| crate::daemon::code_hash(&v));
        self.ex(
            "INSERT INTO approvals(tool_id,capabilities,memory_mb,approved_at,code_hash) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(tool_id) DO UPDATE SET capabilities=excluded.capabilities, memory_mb=excluded.memory_mb, approved_at=excluded.approved_at, code_hash=excluded.code_hash",
            params![tool_id, serde_json::to_string(&caps.to_specs())?, memory_mb, now(), hash],
        )?;
        Ok(())
    }

    /// The code fingerprint a stored grant was given for (None: a grant
    /// from before fingerprints, or no grant).
    pub fn approval_code_hash(&self, tool_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT code_hash FROM approvals WHERE tool_id=?1",
                params![tool_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten())
    }

    /// Record the fingerprint of a grant that predates them.
    pub fn set_approval_code_hash(&self, tool_id: &str, hash: &str) -> Result<()> {
        self.ex(
            "UPDATE approvals SET code_hash=?2 WHERE tool_id=?1",
            params![tool_id, hash],
        )?;
        Ok(())
    }

    pub fn next_skill_version(&self, name: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(v.version),0)+1 FROM skill_versions v JOIN skills s ON s.id=v.skill_id WHERE s.name=?1",
            params![name],
            |r| r.get(0),
        )?)
    }

    /// Record an installed skill version as current. A new install (or new
    /// version) is disabled until the user enables it.
    #[allow(clippy::too_many_arguments)]
    pub fn add_skill_version(
        &self,
        name: &str,
        description: &str,
        version: i64,
        path: &str,
        source: &str,
        author: &str,
        has_scripts: bool,
    ) -> Result<formless_protocol::SkillInfo> {
        self.transaction(|st| {
            st.add_skill_version_locked(
                name,
                description,
                version,
                path,
                source,
                author,
                has_scripts,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn add_skill_version_locked(
        &self,
        name: &str,
        description: &str,
        version: i64,
        path: &str,
        source: &str,
        author: &str,
        has_scripts: bool,
    ) -> Result<formless_protocol::SkillInfo> {
        let before = self.get_skill(name)?.map(|info| info.description);
        let screened = crate::descriptions::screen(description);
        let raw_description = description;
        let description = screened.text.as_str();
        let t = now();
        self.ex(
            "INSERT INTO skills(id,name,description,current_version,enabled,source,author,has_scripts,created_at,updated_at)
             VALUES(?1,?2,?3,?4,0,?5,?6,?7,?8,?8)
             ON CONFLICT(name) DO UPDATE SET description=excluded.description, current_version=excluded.current_version,
               enabled=0, source=excluded.source, author=excluded.author, has_scripts=excluded.has_scripts,
               retired=0, retire_reason=NULL, updated_at=excluded.updated_at",
            params![uuid::Uuid::new_v4().to_string(), name, description, version, source, author, has_scripts, t],
        )?;
        self.ex(
            "INSERT OR REPLACE INTO skill_versions(skill_id,version,path,created_at) SELECT id,?2,?3,?4 FROM skills WHERE name=?1",
            params![name, version, path, t],
        )?;
        self.record_description_review(
            "skill",
            name,
            version,
            source,
            before.as_deref(),
            raw_description,
        )?;
        self.get_skill(name)?.context("skill vanished")
    }

    fn row_skill(r: &rusqlite::Row) -> rusqlite::Result<formless_protocol::SkillInfo> {
        Ok(formless_protocol::SkillInfo {
            description_review: crate::descriptions::screen(&r.get::<_, String>("description")?),
            description_reviews: Vec::new(),
            name: r.get("name")?,
            description: crate::descriptions::screen(&r.get::<_, String>("description")?).text,
            version: r.get("current_version")?,
            enabled: r.get::<_, i64>("enabled")? != 0,
            source: r.get("source")?,
            author: r.get("author")?,
            has_scripts: r.get::<_, i64>("has_scripts")? != 0,
            script_flags: Vec::new(),
            script_classification_error: None,
            retired: r.get::<_, i64>("retired")? != 0,
            loads: r.get("loads")?,
            runs: r.get("runs")?,
            runs_completed: r.get("runs_completed")?,
            created_at: r.get("created_at")?,
            updated_at: r.get("updated_at")?,
            retire_reason: r.get("retire_reason")?,
        })
    }

    /// Avoid unused history aggregates; malformed omitted fields are not decoded.
    pub(crate) fn skill_summaries(&self) -> Result<Vec<SkillSummary>> {
        let mut stmt =
            self.ps("SELECT name,description,enabled,retired FROM skills ORDER BY name")?;
        let rows = stmt
            .query_map([], |row| {
                Ok(SkillSummary {
                    name: row.get(0)?,
                    description: crate::descriptions::screen(&row.get::<_, String>(1)?).text,
                    enabled: row.get::<_, i64>(2)? != 0,
                    retired: row.get::<_, i64>(3)? != 0,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Export still reads each Skill through get_skill; only enumeration is lean.
    pub(crate) fn skill_names(&self) -> Result<Vec<String>> {
        let mut stmt = self.ps("SELECT name FROM skills ORDER BY name")?;
        let rows = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn list_skills(&self) -> Result<Vec<formless_protocol::SkillInfo>> {
        let mut stmt = self.ps(&format!(
            "SELECT {SKILL_COLS} FROM skills s ORDER BY s.name"
        ))?;
        let rows = stmt
            .query_map([], Self::row_skill)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn get_skill(&self, name: &str) -> Result<Option<formless_protocol::SkillInfo>> {
        let mut info = self
            .conn
            .query_row(
                &format!("SELECT {SKILL_COLS} FROM skills s WHERE s.name=?1"),
                params![name],
                Self::row_skill,
            )
            .optional()?;
        if let Some(info) = &mut info {
            info.description_reviews = self.description_reviews(Some("skill"), Some(name), 20)?;
            if let Some(review) = info.description_reviews.iter().find(|review| {
                review.version == info.version && review.after.text == info.description
            }) {
                info.description_review = review.after.clone();
            }
        }
        Ok(info)
    }

    /// Installed folder of the skill's current version.
    pub fn skill_path(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT v.path FROM skills s JOIN skill_versions v ON v.skill_id=s.id AND v.version=s.current_version WHERE s.name=?1",
                params![name],
                |r| r.get(0),
            )
            .ok())
    }

    /// Names and even version numbers can recur after removal and reinstall.
    pub(crate) fn skill_toggle_state(&self, name: &str) -> Result<Option<(String, i64, bool)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id,current_version,enabled FROM skills WHERE name=?1",
                params![name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?)
    }

    /// Bind a reviewed disable or its user undo to the same installation.
    /// The writer transaction keeps a replacement from racing the toggle.
    pub(crate) fn set_reviewed_skill_enabled(
        &self,
        name: &str,
        skill_id: &str,
        version: i64,
        enabled: bool,
    ) -> Result<bool> {
        self.transaction(|st| {
            if !st
                .skill_toggle_state(name)?
                .is_some_and(|(id, v, _)| id == skill_id && v == version)
            {
                return Ok(false);
            }
            st.set_skill_enabled(name, enabled)
        })
    }

    /// Enabling also restores a retired skill.
    pub fn set_skill_enabled(&self, name: &str, enabled: bool) -> Result<bool> {
        Ok(self.ex(
            "UPDATE skills SET enabled=?2, retired=CASE WHEN ?2 THEN 0 ELSE retired END,
               retire_reason=CASE WHEN ?2 THEN NULL ELSE retire_reason END, updated_at=?3 WHERE name=?1",
            params![name, enabled, now()],
        )? > 0)
    }

    /// Record a skill load. An empty Run ID represents a manual load.
    pub fn record_skill_load(&self, name: &str, session_id: &str, run_id: &str) -> Result<()> {
        self.ex(
            "INSERT INTO skill_loads(skill_id, session_id, run_id, created_at) SELECT id, ?2, NULLIF(?3,''), ?4 FROM skills WHERE name=?1",
            params![name, session_id, run_id, now()],
        )?;
        Ok(())
    }

    /// Retire auto-created skills that are unused (no load since `cutoff`,
    /// counting from their latest version) or unhelpful (Runs that loaded
    /// them complete without follow-up less often than `min_rate`, once there
    /// are `min_runs` completed or failed Runs).
    /// Returns the retired names; they stay restorable.
    pub fn retire_auto_skills(
        &self,
        cutoff: Option<&str>,
        min_rate: f64,
        min_runs: i64,
    ) -> Result<Vec<String>> {
        let mut retired = Vec::new();
        for s in self.list_skills()? {
            if s.author != "auto" || s.retired {
                continue;
            }
            let idle = match cutoff {
                Some(c) => {
                    s.updated_at.as_str() < c
                        && !self.conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM skill_loads l JOIN skills k ON k.id=l.skill_id WHERE k.name=?1 AND l.created_at>=?2)",
                            params![s.name, c],
                            |r| r.get::<_, bool>(0),
                        )?
                }
                None => false,
            };
            let (judged_runs, judged_successes): (i64, i64) = self.conn.query_row(
                "SELECT COUNT(DISTINCT CASE WHEN r.status IN ('completed','failed') THEN l.run_id END),
                        COUNT(DISTINCT CASE WHEN r.status='completed' AND r.followup='' THEN l.run_id END)
                 FROM skill_loads l JOIN skills k ON k.id=l.skill_id JOIN runs r ON r.id=l.run_id
                 WHERE k.name=?1",
                params![s.name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let unhelpful = judged_runs >= min_runs.max(1)
                && (judged_successes as f64) < min_rate * judged_runs as f64;
            if idle || unhelpful {
                let reason = if unhelpful {
                    format!(
                        "unhelpful: {} of {} finished Runs that loaded it completed without follow-up",
                        judged_successes, judged_runs
                    )
                } else {
                    "unused: not loaded since it was last changed".to_string()
                };
                self.ex(
                    "UPDATE skills SET retired=1, enabled=0, retire_reason=?3, updated_at=?2 WHERE name=?1",
                    params![s.name, now(), reason],
                )?;
                retired.push(s.name);
            }
        }
        Ok(retired)
    }

    /// Registry Tools a Run called, in order, with input and status.
    pub fn run_invocations(&self, run_id: &str) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.ps(
            "SELECT t.name, i.input, i.status FROM invocations i JOIN tools t ON t.id=i.tool_id
             WHERE i.run_id=?1 ORDER BY i.created_at, i.rowid",
        )?;
        let rows = stmt
            .query_map(params![run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Names only for pattern detection. Input/status conversion is intentionally
    /// reserved for full invocation reads used by distillation.
    fn run_tool_names(&self, run_id: &str) -> Result<Vec<String>> {
        let mut stmt = self.ps(
            "SELECT t.name FROM invocations i JOIN tools t ON t.id=i.tool_id
             WHERE i.run_id=?1 ORDER BY i.created_at, i.rowid",
        )?;
        let rows = stmt
            .query_map(params![run_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Whether a completed Run in another Session called the same Tools in
    /// the same order (a repeated pattern worth a skill).
    pub fn tool_sequence_seen_elsewhere(&self, session_id: &str, seq: &[String]) -> Result<bool> {
        let mut stmt = self.ps(
            "SELECT r.id FROM runs r WHERE r.session_id!=?1 AND r.status='completed'
               AND EXISTS(SELECT 1 FROM invocations i WHERE i.run_id=r.id)
             ORDER BY r.created_at DESC LIMIT 500",
        )?;
        let runs: Vec<String> = stmt
            .query_map(params![session_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for run in runs {
            let other = self.run_tool_names(&run)?;
            if other == seq {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a Run loaded any skill (then it was already guided by one).
    pub fn run_loaded_skill(&self, run_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM skill_loads WHERE run_id=?1)",
            params![run_id],
            |r| r.get(0),
        )?)
    }

    /// Delete a skill's rows; returns its version folders to remove.
    pub fn remove_skill(&self, name: &str) -> Result<Vec<String>> {
        let mut stmt = self.ps(
            "SELECT v.path FROM skill_versions v JOIN skills s ON s.id=v.skill_id WHERE s.name=?1",
        )?;
        let paths: Vec<String> = stmt
            .query_map(params![name], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        self.conn
            .execute("DELETE FROM skills WHERE name=?1", params![name])?;
        Ok(paths)
    }

    fn row_memory(r: &rusqlite::Row) -> rusqlite::Result<formless_protocol::MemoryInfo> {
        Ok(formless_protocol::MemoryInfo {
            id: r.get("id")?,
            text: r.get("text")?,
            scope: r.get("scope")?,
            author: r.get("author")?,
            session_id: r.get("session_id")?,
            enabled: r.get::<_, i64>("enabled")? != 0,
            created_at: r.get("created_at")?,
            updated_at: r.get("updated_at")?,
            last_used: r.get("last_used")?,
        })
    }

    /// Older databases can contain spelling variants of the same project scope.
    fn duplicate_memory(
        &self,
        scope: &str,
        key: &str,
        exclude: Option<&str>,
    ) -> Result<Option<String>> {
        let exact = self.conn.query_row(
            "SELECT id FROM memories WHERE scope=?1 AND dedup_key=?2 AND (?3 IS NULL OR id<>?3)",
            params![scope, key, exclude],
            |row| row.get(0),
        ).optional()?;
        if exact.is_some() || scope == "global" {
            return Ok(exact);
        }
        let mut stmt = self.ps("SELECT id,scope FROM memories WHERE dedup_key=?1 AND (?2 IS NULL OR id<>?2) ORDER BY rowid")?;
        let mut rows = stmt.query(params![key, exclude])?;
        while let Some(row) = rows.next()? {
            let stored: String = row.get(1)?;
            if crate::memory::normalize_scope(&stored).as_deref().ok() == Some(scope) {
                return Ok(Some(row.get(0)?));
            }
        }
        Ok(None)
    }

    /// Save a memory note; a duplicate (same scope, same text ignoring
    /// case and spacing) refreshes the existing note instead. Returns the
    /// note and whether it is new.
    pub fn add_memory(
        &self,
        text: &str,
        scope: &str,
        author: &str,
        session_id: Option<&str>,
    ) -> Result<(formless_protocol::MemoryInfo, bool)> {
        let max = if author == "optimiser" {
            crate::memory::MAX_OPTIMISER_CHARS
        } else {
            crate::memory::MAX_CHARS
        };
        crate::memory::validate_len(text, max)?;
        let scope = crate::memory::normalize_scope(scope)?;
        let key = crate::memory::dedup_key(text);
        let t = now();
        self.transaction(|st| {
            if let Some(id) = st.duplicate_memory(&scope, &key, None)? {
                st.ex(
                    "UPDATE memories SET scope=?3,updated_at=?2 WHERE id=?1",
                    params![id, t, scope],
                )?;
                return Ok((st.get_memory(&id)?.context("memory vanished")?, false));
            }
            let text = crate::memory::clean(text);
            let id = insert_short_id('m', "memory", uuid::Uuid::new_v4, |id| {
                st.ex(
                    "INSERT INTO memories(id,text,dedup_key,scope,author,session_id,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?7)
                     ON CONFLICT(id) DO NOTHING",
                    params![id, text, key, scope, author, session_id, t],
                )
            })?;
            Ok((st.get_memory(&id)?.context("memory vanished")?, true))
        })
    }

    pub fn get_memory(&self, id: &str) -> Result<Option<formless_protocol::MemoryInfo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM memories WHERE id=?1",
                params![id],
                Self::row_memory,
            )
            .ok())
    }

    pub fn list_memories(&self) -> Result<Vec<formless_protocol::MemoryInfo>> {
        self.memory_rows(
            "SELECT * FROM memories ORDER BY scope, created_at, rowid",
            [],
        )
    }

    fn memory_rows(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<formless_protocol::MemoryInfo>> {
        let mut stmt = self.ps(sql)?;
        let mut rows: Vec<formless_protocol::MemoryInfo> = stmt
            .query_map(params, Self::row_memory)?
            .collect::<rusqlite::Result<_>>()?;
        for memory in &mut rows {
            if let Ok(scope) = crate::memory::normalize_scope(&memory.scope) {
                memory.scope = scope;
            }
        }
        Ok(rows)
    }

    /// Edit a note's text, scope or enabled flag.
    pub fn update_memory(
        &self,
        id: &str,
        text: Option<&str>,
        scope: Option<&str>,
        enabled: Option<bool>,
    ) -> Result<Option<formless_protocol::MemoryInfo>> {
        let Some(cur) = self.get_memory(id)? else {
            return Ok(None);
        };
        let revalidate_text_and_scope = text.is_some() || scope.is_some();
        let text_was_provided = text.is_some();
        let text = text.unwrap_or(&cur.text);
        let scope = scope.unwrap_or(&cur.scope);
        let scope = if revalidate_text_and_scope {
            let max_chars = if cur.author == "optimiser" {
                crate::memory::MAX_OPTIMISER_CHARS
            } else {
                crate::memory::MAX_CHARS
            };
            crate::memory::validate_len(text, max_chars)?;
            crate::memory::normalize_scope(scope)?
        } else {
            scope.to_owned()
        };
        let dedup_key = crate::memory::dedup_key(text);
        let stored_text = if text_was_provided {
            crate::memory::clean(text)
        } else {
            cur.text.clone()
        };
        let detach_proposal = stored_text != cur.text
            || scope != cur.scope
            || enabled.unwrap_or(cur.enabled) != cur.enabled;
        self.transaction(|st| {
            if revalidate_text_and_scope && st.duplicate_memory(&scope, &dedup_key, Some(id))?.is_some() {
                anyhow::bail!(
                    "memory duplicate: another note already has this text in the selected scope; edit that note instead"
                );
            }
            st.ex(
                "UPDATE memories SET text=?2, dedup_key=?3, scope=?4, enabled=?5, updated_at=?6, proposal_id=CASE WHEN ?7 THEN NULL ELSE proposal_id END WHERE id=?1",
                params![
                    id,
                    stored_text,
                    dedup_key,
                    scope,
                    enabled.unwrap_or(cur.enabled),
                    now(),
                    detach_proposal
                ],
            )?;
            st.get_memory(id)
        })
    }

    pub fn delete_memory(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM memories WHERE id=?1", params![id])?
            > 0)
    }

    /// Which memories a Run's prompt carried.
    pub fn set_run_memories(&self, run_id: &str, ids: &[String]) -> Result<()> {
        for id in ids {
            self.ex(
                "INSERT OR IGNORE INTO run_memories(run_id, memory_id)
                 SELECT ?1,id FROM memories WHERE id=?2 AND EXISTS(SELECT 1 FROM runs WHERE id=?1)",
                params![run_id, id],
            )?;
        }
        Ok(())
    }

    /// Only the linked notes, with the same current fields and order as list_memories.
    pub fn run_memories(&self, run_id: &str) -> Result<Vec<formless_protocol::MemoryInfo>> {
        self.memory_rows(RUN_MEMORIES_SQL, [run_id])
    }

    /// Usage needs no note text. Both endpoints cascade on deletion since v88.
    pub(crate) fn run_memory_count(&self, run_id: &str) -> Result<i64> {
        Ok(self
            .ps(RUN_MEMORY_COUNT_SQL)?
            .query_row([run_id], |row| row.get(0))?)
    }

    /// Mark the enabled notes as used (a Session's prompt included them).
    pub fn touch_memories(&self) -> Result<()> {
        self.ex(
            "UPDATE memories SET last_used=?1 WHERE enabled=1",
            params![now()],
        )?;
        Ok(())
    }

    /// Keep the historical identity and its grants separate when an old lossy
    /// MCP name now belongs to another remote tool.
    pub(crate) fn archive_mcp_registry_alias(&self, id: &str) -> Result<()> {
        let archived = format!("mcp__retired.{id}");
        self.registry_ex(
            "UPDATE tools SET retired=1, name=?2, name_lower=?2, updated_at=?3 WHERE id=?1",
            params![id, archived, now()],
        )?;
        Ok(())
    }

    /// Whether the user has approved using this MCP server at all.
    pub fn mcp_server_approved(&self, server: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM mcp_server_grants WHERE server=?1)",
            params![server],
            |r| r.get(0),
        )?)
    }

    pub fn approve_mcp_server(&self, server: &str) -> Result<()> {
        self.ex(
            "INSERT OR REPLACE INTO mcp_server_grants(server, approved_at) VALUES(?1, ?2)",
            params![server, now()],
        )?;
        Ok(())
    }

    pub fn revoke_mcp_server(&self, server: &str) -> Result<()> {
        self.ex(
            "DELETE FROM mcp_server_grants WHERE server=?1",
            params![server],
        )?;
        Ok(())
    }

    /// Always deny this Capability spec, for every Tool (SPEC §10.3).
    pub fn add_denial(&self, capability: &str, tool_name: &str, by: &str) -> Result<()> {
        self.ex(
            "INSERT OR REPLACE INTO denials(capability,tool_name,denied_by,created_at) VALUES(?1,?2,?3,?4)",
            params![capability, tool_name, by, now()],
        )?;
        Ok(())
    }

    pub fn list_denials(&self) -> Result<Vec<formless_protocol::DenialInfo>> {
        let mut stmt = self.ps(
            "SELECT capability, tool_name, denied_by, created_at FROM denials ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(formless_protocol::DenialInfo {
                    capability: r.get(0)?,
                    tool_name: r.get(1)?,
                    denied_by: r.get(2)?,
                    created_at: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Forget one remembered denial, or (None) all; returns how many.
    pub fn forget_denial(&self, capability: Option<&str>) -> Result<usize> {
        Ok(self.ex(
            "DELETE FROM denials WHERE ?1 IS NULL OR capability = ?1",
            params![capability],
        )?)
    }

    /// Actual server bindings for search and chain hints. Registry labels can
    /// be sanitized or truncated and cannot be decoded into capabilities.
    pub(crate) fn mcp_server_bindings<'a>(
        &self,
        names: impl Iterator<Item = &'a String>,
    ) -> Result<std::collections::HashMap<String, String>> {
        use rusqlite::OptionalExtension;
        let mut stmt = self.ps("SELECT cap.value FROM tools t
             JOIN tool_versions v ON v.tool_id=t.id AND v.version=t.current_version
             JOIN json_each(v.capabilities) cap
             WHERE t.name_lower=?1 AND t.retired=0 AND cap.value GLOB 'mcp:*' LIMIT 1")?;
        let mut bindings = std::collections::HashMap::new();
        for name in names {
            if !bindings.contains_key(name) {
                if let Some(cap) = stmt
                    .query_row([name.to_ascii_lowercase()], |r| r.get::<_, String>(0))
                    .optional()?
                {
                    bindings.insert(name.clone(), cap);
                }
            }
        }
        Ok(bindings)
    }

    /// Pairs of raw MCP tools the agent called back to back (top-level
    /// calls, nothing between them) since `since`, with the number of
    /// Runs each pair occurred in, most frequent first.
    pub fn mcp_call_pairs(&self, since: &str) -> Result<Vec<((String, String), i64)>> {
        let mut stmt = self.ps(
            "SELECT i.run_id, t.name FROM invocations i JOIN tools t ON t.id = i.tool_id
             WHERE i.parent_id IS NULL AND i.run_id IS NOT NULL AND i.created_at >= ?1
               AND i.status = 'success'
             ORDER BY i.run_id, i.created_at, i.rowid",
        )?;
        let rows = stmt
            .query_map(params![since], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut runs: std::collections::HashMap<(String, String), std::collections::HashSet<&str>> =
            Default::default();
        for w in rows.windows(2) {
            let ((run_a, a), (run_b, b)) = (&w[0], &w[1]);
            if run_a == run_b
                && a != b
                && a.starts_with(crate::mcp::PREFIX)
                && b.starts_with(crate::mcp::PREFIX)
            {
                runs.entry((a.clone(), b.clone()))
                    .or_default()
                    .insert(run_a);
            }
        }
        let mut out: Vec<_> = runs
            .into_iter()
            .map(|(pair, r)| (pair, r.len() as i64))
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(out)
    }

    /// Stop suggesting the chain `first` → `second` (#771).
    pub fn dismiss_mcp_chain(&self, first: &str, second: &str) -> Result<()> {
        self.ex(
            "INSERT OR REPLACE INTO dismissed_mcp_chains (first, second, dismissed_at) VALUES (?1, ?2, ?3)",
            params![first, second, now()],
        )?;
        Ok(())
    }

    pub fn dismissed_mcp_chains(&self) -> Result<std::collections::HashSet<(String, String)>> {
        let mut stmt = self.ps("SELECT first, second FROM dismissed_mcp_chains")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The output of the latest successful Invocation of the Tool called
    /// `name` with exactly this (redacted) input, if one was recorded.
    pub fn recorded_output(&self, name: &str, input: &str) -> Result<Option<String>> {
        use rusqlite::OptionalExtension;
        Ok(self
            .conn
            .query_row(
                "SELECT i.output FROM invocations i JOIN tools t ON t.id = i.tool_id
                 WHERE t.name = ?1 AND i.input = ?2 AND i.status = 'success'
                 ORDER BY i.created_at DESC LIMIT 1",
                params![name, input],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Raw MCP tools (`mcp__*`) that a live, non-MCP Tool has called, with
    /// those wrapper Tools' names (sorted): known from nested Invocations,
    /// nothing is declared (SPEC §7.1).
    pub fn mcp_wrappers(&self) -> Result<std::collections::HashMap<String, Vec<String>>> {
        let mut stmt = self.ps("SELECT DISTINCT ct.name, pt.name FROM invocations c
             JOIN invocations p ON p.id = c.parent_id
             JOIN tools ct ON ct.id = c.tool_id
             JOIN tools pt ON pt.id = p.tool_id
             WHERE ct.name LIKE 'mcp\\_\\_%' ESCAPE '\\'
               AND pt.name NOT LIKE 'mcp\\_\\_%' ESCAPE '\\'
               AND pt.retired = 0 AND pt.disabled = 0
             ORDER BY 1, 2")?;
        let mut out: std::collections::HashMap<String, Vec<String>> = Default::default();
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (raw, wrapper) = row?;
            out.entry(raw).or_default().push(wrapper);
        }
        Ok(out)
    }

    /// Persist one comparable successful physical request observation. Missing
    /// usage is never a zero-token training sample.
    pub fn observe_prompt_tokens(
        &self,
        provider: &str,
        model: &str,
        raw: usize,
        reported: u64,
    ) -> Result<()> {
        if raw == 0 || reported == 0 {
            return Ok(());
        }
        let sample = (reported as f64 / raw as f64)
            .clamp(crate::tokens::MIN_RATIO, crate::tokens::MAX_RATIO);
        self.ex(
            "INSERT INTO token_calibration(provider_key,model,ratio,samples) VALUES(?1,?2,?3,1)
             ON CONFLICT(provider_key,model) DO UPDATE SET
             ratio=MAX(?4,MIN(?5,token_calibration.ratio*(1-?6)+?7*?6)), samples=token_calibration.samples+1",
            params![provider, model, 1.0 + crate::tokens::ALPHA * (sample - 1.0), crate::tokens::MIN_RATIO, crate::tokens::MAX_RATIO, crate::tokens::ALPHA, sample],
        )?;
        Ok(())
    }

    pub fn token_ratio(&self, provider: &str, model: &str) -> Result<f64> {
        use rusqlite::OptionalExtension;
        let ratio: Option<f64> = self
            .conn
            .query_row(
                "SELECT ratio FROM token_calibration WHERE provider_key=?1 AND model=?2",
                params![provider, model],
                |r| r.get(0),
            )
            .optional()?;
        Ok(ratio
            .filter(|r| r.is_finite())
            .unwrap_or(1.0)
            .clamp(crate::tokens::MIN_RATIO, crate::tokens::MAX_RATIO))
    }

    /// Record one provider request's reported token usage (one Run step).
    pub fn record_usage(
        &self,
        session_id: &str,
        run_id: &str,
        model: &str,
        usage: &crate::provider::Usage,
    ) -> Result<()> {
        self.record_usage_from(session_id, run_id, model, usage, "run")
    }

    /// Record a provider request made on a Run's behalf: `source` is "run"
    /// for its own steps, "llm" for `llm.complete`, "agent" for sub-agents.
    pub fn record_usage_from(
        &self,
        session_id: &str,
        run_id: &str,
        model: &str,
        usage: &crate::provider::Usage,
        source: &str,
    ) -> Result<()> {
        self.record_usage_full(session_id, run_id, "", model, usage, source)
    }

    /// [`Self::record_usage_from`] naming the provider that served it, so
    /// its own prices apply (#810).
    pub fn record_usage_full(
        &self,
        session_id: &str,
        run_id: &str,
        provider: &str,
        model: &str,
        usage: &crate::provider::Usage,
        source: &str,
    ) -> Result<()> {
        self.ex(
            "INSERT INTO run_usage(session_id,run_id,model,prompt_tokens,completion_tokens,reasoning_tokens,cached_tokens,cache_write_tokens,cost,created_at,source,provider,usage_complete,cost_unknown) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![
                session_id,
                run_id,
                model,
                usage.prompt_tokens as i64,
                usage.completion_tokens as i64,
                usage.reasoning_tokens as i64,
                usage.cached_tokens as i64,
                usage.cache_write_tokens as i64,
                usage.cost,
                now(),
                source,
                provider,
                i64::from(usage.reported==3),
                i64::from(usage.cost_unknown && usage.cost.is_none())
            ],
        )?;
        Ok(())
    }

    /// Tokens the daemon's own calls of `source_prefix` (e.g. `optimiser`)
    /// reported today, UTC (#806).
    pub fn internal_tokens_today(&self, source_prefix: &str) -> Result<i64> {
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(prompt_tokens + completion_tokens),0) FROM run_usage
             WHERE created_at >= ?1 AND substr(source,1,length(?2))=?2",
            params![today, source_prefix],
            |r| r.get(0),
        )?)
    }

    /// Hold an attachment for the Session's next user message.
    pub fn add_pending_attachment(&self, session_id: &str, att: &Value) -> Result<()> {
        self.ex(
            "INSERT INTO pending_attachments(session_id, att, created_at) VALUES(?1,?2,?3)",
            params![session_id, att.to_string(), now()],
        )?;
        Ok(())
    }

    /// The Session's held attachments, oldest first.
    pub fn pending_attachments(&self, session_id: &str) -> Result<Vec<Value>> {
        let mut stmt =
            self.ps("SELECT att FROM pending_attachments WHERE session_id=?1 ORDER BY rowid")?;
        let rows = stmt
            .query_map(params![session_id], |r| r.get::<_, String>(0))?
            .filter_map(|r| r.ok().and_then(|t| serde_json::from_str(&t).ok()))
            .collect();
        Ok(rows)
    }

    /// Strict bounded metadata read: never silently omits corrupt rows.
    /// The SQL projection avoids loading an oversized individual metadata value.
    pub fn pending_attachment_inventory(&self, session_id: &str) -> Result<Vec<Value>> {
        let max_rows = formless_protocol::PENDING_ATTACHMENT_MAX_ENTRIES;
        let max_bytes = formless_protocol::PENDING_ATTACHMENT_METADATA_BYTES;
        let mut stmt=self.ps("SELECT length(CAST(att AS BLOB)), CASE WHEN length(CAST(att AS BLOB))<=?2 THEN att ELSE NULL END FROM pending_attachments WHERE session_id=?1 ORDER BY rowid LIMIT ?3")?;
        let rows = stmt.query_map(
            params![session_id, max_bytes as i64, (max_rows + 1) as i64],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
        )?;
        let mut out = Vec::new();
        let mut bytes = 0usize;
        for row in rows {
            let (size, text) = row?;
            if out.len() >= max_rows || size < 0 || size as u64 > max_bytes as u64 {
                return Err(anyhow!(
                    "pending attachment inventory exceeds metadata bounds"
                ));
            }
            let text = text.context("pending attachment metadata unavailable")?;
            bytes = bytes.saturating_add(text.len());
            if bytes > max_bytes {
                return Err(anyhow!(
                    "pending attachment inventory exceeds metadata bounds"
                ));
            }
            let value: Value =
                serde_json::from_str(&text).context("pending attachment metadata is corrupt")?;
            if !value.is_object() {
                return Err(anyhow!("pending attachment metadata is not a record"));
            }
            out.push(value);
        }
        Ok(out)
    }

    /// Take the Session's held attachments (they go with its next message).
    pub fn take_pending_attachments(&self, session_id: &str) -> Result<Vec<Value>> {
        let out = self.pending_attachments(session_id)?;
        self.ex(
            "DELETE FROM pending_attachments WHERE session_id=?1",
            params![session_id],
        )?;
        Ok(out)
    }

    /// Drop the held attachment whose id (or, for a referenced file, path)
    /// is `key`; returns it.
    pub fn remove_pending_attachment(&self, session_id: &str, key: &str) -> Result<Option<Value>> {
        let rows: Vec<(i64, String)> = {
            let mut stmt = self.ps(
                "SELECT rowid, att FROM pending_attachments WHERE session_id=?1 ORDER BY rowid",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            rows
        };
        for (rowid, text) in rows {
            let Ok(att) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if att["id"].as_str() == Some(key) || att["path"].as_str() == Some(key) {
                self.ex(
                    "DELETE FROM pending_attachments WHERE rowid=?1",
                    params![rowid],
                )?;
                return Ok(Some(att));
            }
        }
        Ok(None)
    }

    /// Held attachments never sent and older than `before` (RFC 3339),
    /// taken off the queue and returned so their files can go.
    pub fn expire_pending_attachments(&self, before: &str) -> Result<Vec<Value>> {
        let rows: Vec<Value> = {
            let mut stmt = self.ps("SELECT att FROM pending_attachments WHERE created_at < ?1")?;
            let rows = stmt
                .query_map(params![before], |r| r.get::<_, String>(0))?
                .filter_map(|r| r.ok().and_then(|t| serde_json::from_str(&t).ok()))
                .collect();
            rows
        };
        self.ex(
            "DELETE FROM pending_attachments WHERE created_at < ?1",
            params![before],
        )?;
        Ok(rows)
    }

    /// Summed (prompt, completion, cached) tokens per model.
    pub fn usage_by_model(
        &self,
        since: Option<&str>,
    ) -> Result<std::collections::HashMap<String, (i64, i64, i64)>> {
        let mut stmt = self.ps(&usage_by_model_sql(since.is_some()))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(since), |r| {
                Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Token use since `since` grouped by `by` ("model", "provider",
    /// "purpose", "role", the immutable "session" ID, else the UTC day),
    /// then by provider and model for pricing.
    pub fn usage_grouped(&self, since: Option<&str>, by: &str) -> Result<Vec<GroupedUsage>> {
        self.query_usage_groups(since, by, None, |usage, _| usage)
    }

    pub(crate) fn usage_grouped_with_labels(
        &self,
        since: Option<&str>,
        by: &str,
        utc_offset_minutes: Option<i32>,
    ) -> Result<Vec<(GroupedUsage, Option<String>)>> {
        self.query_usage_groups(since, by, utc_offset_minutes, |usage, label| (usage, label))
    }

    fn query_usage_groups<T>(
        &self,
        since: Option<&str>,
        by: &str,
        utc_offset_minutes: Option<i32>,
        project: impl Fn(GroupedUsage, Option<String>) -> T,
    ) -> Result<Vec<T>> {
        let mut stmt = self.ps(&grouped_usage_sql(by, since.is_some(), utc_offset_minutes))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(since), |r| {
                let usage = (
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                );
                Ok(project(usage, r.get(9)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Summed usage of a Run's provider requests.
    pub fn run_usage(&self, run_id: &str) -> Result<crate::provider::Usage> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(prompt_tokens),0), COALESCE(SUM(completion_tokens),0), COALESCE(SUM(reasoning_tokens),0), COALESCE(SUM(cached_tokens),0), COALESCE(SUM(cache_write_tokens),0),COALESCE(MAX(cost_unknown),0) FROM run_usage WHERE run_id=?1",
            params![run_id],
            |r| {
                Ok(crate::provider::Usage {
                    prompt_tokens: r.get::<_, i64>(0)? as u64,
                    completion_tokens: r.get::<_, i64>(1)? as u64,
                    reasoning_tokens: r.get::<_, i64>(2)? as u64,
                    cached_tokens: r.get::<_, i64>(3)? as u64,
                    cache_write_tokens: r.get::<_, i64>(4)? as u64,
                    cost_unknown:r.get(5)?,
                    ..Default::default()
                })
            },
        )?)
    }

    /// The Session's latest real prompt size, if one was reported since its
    /// latest compaction checkpoint (older ones describe a longer context).
    pub fn last_prompt_tokens(&self, session_id: &str) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT prompt_tokens FROM run_usage WHERE session_id=?1 AND source='run' \
                 AND created_at > COALESCE((SELECT MAX(created_at) FROM checkpoints WHERE session_id=?1), '') \
                 ORDER BY rowid DESC LIMIT 1",
                params![session_id],
                |r| r.get::<_, i64>(0),
            )
            .ok()
            .map(|n| n as u64))
    }

    /// (id, path, bytes, created_at) of every artifact, oldest first.
    pub fn list_artifacts(&self) -> Result<Vec<(String, String, i64, String)>> {
        let mut stmt = self
            .ps("SELECT id, path, bytes, created_at FROM artifacts ORDER BY created_at, rowid")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub(crate) fn artifact_usage(&self) -> Result<(usize, u64)> {
        let (count, bytes): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN bytes > 0 THEN bytes ELSE 0 END), 0) FROM artifacts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok((count as usize, bytes as u64))
    }

    /// (session id, path, bytes) of one artifact.
    pub fn get_artifact(&self, id: &str) -> Result<Option<(Option<String>, String, i64)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT session_id, path, bytes FROM artifacts WHERE id=?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    /// Paths of a Session's artifacts (to delete with it).
    pub(crate) fn session_artifact_records(
        &self,
        session_id: &str,
    ) -> Result<Vec<(String, String)>> {
        Ok(self
            .conn
            .prepare("SELECT id,path FROM artifacts WHERE session_id=?1")?
            .query_map([session_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub(crate) fn orphaned_artifact_records(&self) -> Result<Vec<(String, String)>> {
        Ok(self.conn.prepare("SELECT id,session_id FROM artifacts WHERE session_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM sessions WHERE sessions.id=artifacts.session_id)")?
            .query_map([],|row|Ok((row.get(0)?,row.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }
    pub(crate) fn artifact_reference_sessions(&self) -> Result<Vec<String>> {
        Ok(self
            .conn
            .prepare("SELECT id FROM sessions")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub(crate) fn session_references_artifact(
        &self,
        id: &str,
        session: &str,
        owner: &str,
    ) -> Result<bool> {
        crate::attachment_access::session_references_artifact(&self.conn, id, session, owner)
    }

    /// Paths of a Session's artifacts (to delete with it).
    pub fn session_artifact_paths(&self, session_id: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM artifacts WHERE session_id=?1")?;
        let rows = stmt
            .query_map(params![session_id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(rows)
    }

    pub fn delete_artifact_rows(&self, ids: &[String]) -> Result<()> {
        for id in ids {
            self.conn
                .execute("DELETE FROM artifacts WHERE id=?1", params![id])?;
        }
        Ok(())
    }

    /// Mark the attachments with these artifact ids as expired in the
    /// messages that carry them, so every client and the model's history
    /// say so instead of pointing at a removed file (#858).
    pub fn delete_session_artifact_rows(&self, session_id: &str) -> Result<()> {
        self.ex(
            "DELETE FROM artifacts WHERE session_id=?1",
            params![session_id],
        )?;
        Ok(())
    }

    pub fn save_artifact(
        &self,
        session_id: Option<&str>,
        path: &str,
        preview: &str,
        bytes: i64,
    ) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        self.ex(
            "INSERT INTO artifacts(id,session_id,path,preview,bytes,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![id, session_id, path, preview, bytes, now()],
        )?;
        Ok(id)
    }

    pub(crate) fn canvas_artifacts(&self, session_id: &str) -> Result<Vec<CanvasArtifactRecord>> {
        let mut stmt = self.ps("SELECT id,path,preview,bytes,created_at FROM artifacts
             WHERE session_id=?1 AND preview LIKE 'canvas:v1:%'
             ORDER BY created_at,rowid")?;
        let mut rows = stmt
            .query_map([session_id], |row| {
                Ok(CanvasArtifactRecord {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    preview: row.get(2)?,
                    bytes: row.get(3)?,
                    created_at: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.retain(|artifact| {
            let path = std::path::Path::new(&artifact.path);
            if self
                .artifact_root
                .as_deref()
                .is_some_and(|root| path.parent() != Some(root))
            {
                return false;
            }
            let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
                return false;
            };
            let Some(stem) = filename.strip_prefix("canvas-") else {
                return false;
            };
            let Some((id, extension)) = stem.rsplit_once('.') else {
                return false;
            };
            uuid::Uuid::parse_str(id).is_ok()
                && matches!(extension, "md" | "html" | "mmd" | "csv" | "txt")
        });
        Ok(rows)
    }

    // --- Optimiser state (SPEC §8) ---

    /// Success rate over the last `window` executed invocations
    /// (success+failure only). Returns (sample, rate).
    pub fn windowed_success(&self, tool_id: &str, window: usize) -> Result<(i64, Option<f64>)> {
        let (sample, succ): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(status='success'),0) FROM (SELECT status FROM invocations WHERE tool_id=?1 AND version=(SELECT current_version FROM tools WHERE id=?1) AND status IN ('success','failure') ORDER BY created_at DESC,rowid DESC LIMIT ?2)",
            params![tool_id, window as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((
            sample,
            if sample > 0 {
                Some(succ as f64 / sample as f64)
            } else {
                None
            },
        ))
    }

    pub fn windowed_successes(&self, window: usize) -> Result<HashMap<String, (i64, Option<f64>)>> {
        let mut stmt = self.ps("SELECT tool_id,COUNT(*),COALESCE(SUM(status='success'),0)
             FROM (
                 SELECT i.tool_id,i.status,
                        ROW_NUMBER() OVER (PARTITION BY i.tool_id ORDER BY i.created_at DESC,i.rowid DESC) AS position
                 FROM invocations i JOIN tools t ON t.id=i.tool_id
                 WHERE i.version=t.current_version AND i.status IN ('success','failure') AND t.retired=0 AND t.needs_attention=0
             )
             WHERE position<=?1
             GROUP BY tool_id")?;
        let rows = stmt.query_map([window as i64], |row| {
            let tool_id = row.get::<_, String>(0)?;
            let sample = row.get::<_, i64>(1)?;
            let successes = row.get::<_, i64>(2)?;
            let rate = (sample > 0).then(|| successes as f64 / sample as f64);
            Ok((tool_id, (sample, rate)))
        })?;
        Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
    }

    /// Bounded recent terminal inputs, selected without balancing outcomes.
    pub fn replay_set(&self, tool_id: &str) -> Result<Vec<ReplayItem>> {
        let version: Option<i64> = self
            .conn
            .query_row(
                "SELECT current_version FROM tools WHERE id=?1",
                [tool_id],
                |row| row.get(0),
            )
            .optional()?;
        match version {
            Some(version) => self.replay_set_for_version(
                tool_id,
                version,
                crate::config::OptimiserCfg::default().replay_pool_limit,
            ),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn replay_set_for_version(
        &self,
        tool_id: &str,
        version: i64,
        limit: usize,
    ) -> Result<Vec<ReplayItem>> {
        Ok(self
            .replay_pool(tool_id, version, limit)?
            .0
            .into_iter()
            .map(|group| {
                // This legacy view supplies current failure context, not the
                // frozen holdout's any-known-success regression policy.
                let mut item = group.item;
                item.recorded_success = group.latest_success;
                item
            })
            .collect())
    }

    pub fn create_attempt(
        &self,
        tool_id: &str,
        base_version: i64,
        cand: &CandidateData,
        est_tokens: i64,
    ) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        self.ex(
            "INSERT INTO optimiser_attempts(id,tool_id,base_version,status,candidate_code,candidate_description,candidate_input_schema,candidate_output_schema,candidate_capabilities,candidate_memory_mb,est_tokens,created_at) VALUES(?1,?2,?3,'generated',?4,?5,?6,?7,?8,?9,?10,?11)",
            params![id, tool_id, base_version, cand.code, cand.description, cand.input_schema, cand.output_schema, serde_json::to_string(&cand.capabilities)?, cand.memory_mb, est_tokens, now()],
        )?;
        let detail = self.attempt_schema_detail(&id, "generated candidate")?;
        self.ex(
            "UPDATE optimiser_attempts SET detail=?2 WHERE id=?1",
            params![id, detail],
        )?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_attempt(
        &self,
        id: &str,
        status: &str,
        detail: &str,
        candidate_score: Option<f64>,
        baseline_score: Option<f64>,
        replay_total: i64,
        regressions: i64,
    ) -> Result<()> {
        let detail = self.attempt_schema_detail(id, detail)?;
        self.ex(
            "UPDATE optimiser_attempts SET status=?2, detail=?3, candidate_score=?4, baseline_score=?5, replay_total=?6, regressions=?7 WHERE id=?1",
            params![id, status, detail, candidate_score, baseline_score, replay_total, regressions],
        )?;
        Ok(())
    }

    pub fn get_attempt(&self, id: &str) -> Result<Option<AttemptRecord>> {
        let row = self.conn.query_row(
            "SELECT tool_id,base_version,status,candidate_code,candidate_description,candidate_input_schema,candidate_output_schema,candidate_capabilities,candidate_memory_mb FROM optimiser_attempts WHERE id=?1",
            params![id],
            |r| {
                Ok(AttemptRecord {
                    tool_id: r.get(0)?,
                    base_version: r.get(1)?,
                    status: r.get(2)?,
                    candidate: CandidateData {
                        code: r.get(3)?,
                        description: r.get(4)?,
                        input_schema: r.get(5)?,
                        output_schema: r.get(6)?,
                        capabilities: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
                        memory_mb: r.get::<_, i64>(8)? as u32,
                    },
                })
            },
        );
        Ok(row.ok())
    }

    pub fn list_attempts(
        &self,
        tool_id: &str,
        limit: i64,
    ) -> Result<Vec<formless_protocol::OptimiserAttemptInfo>> {
        let mut stmt = self.ps(
            "SELECT id,base_version,status,detail,candidate_score,baseline_score,replay_total,regressions,created_at FROM optimiser_attempts WHERE tool_id=?1 ORDER BY rowid DESC LIMIT ?2",
        )?;
        let mut rows = stmt
            .query_map(params![tool_id, limit], |r| {
                Ok(formless_protocol::OptimiserAttemptInfo {
                    id: r.get(0)?,
                    base_version: r.get(1)?,
                    status: r.get(2)?,
                    detail: r.get(3)?,
                    candidate_score: r.get(4)?,
                    baseline_score: r.get(5)?,
                    replay_total: r.get(6)?,
                    regressions: r.get(7)?,
                    created_at: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for attempt in &mut rows {
            let current = serde_json::from_str::<Value>(&attempt.detail)
                .ok()
                .is_some_and(|detail| {
                    detail.get("format").and_then(Value::as_str)
                        == Some("optimiser-attempt-schema-v1")
                });
            if !current {
                attempt.detail = self.attempt_schema_detail(&attempt.id, &attempt.detail)?;
            }
        }
        Ok(rows)
    }

    pub fn attempts_today(&self, tool_id: &str) -> Result<i64> {
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM optimiser_attempts WHERE tool_id=?1 AND created_at LIKE ?2",
            params![tool_id, format!("{today}%")],
            |r| r.get(0),
        )?)
    }

    pub fn attempt_tokens_today(&self) -> Result<i64> {
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(est_tokens),0) FROM optimiser_attempts WHERE created_at LIKE ?1",
            params![format!("{today}%")],
            |r| r.get(0),
        )?)
    }

    pub fn get_opt_state(&self, tool_id: &str) -> Result<(Option<String>, i64)> {
        let row = self.conn.query_row(
            "SELECT cooldown_until, consecutive_failures FROM tools WHERE id=?1",
            params![tool_id],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?)),
        );
        Ok(row.unwrap_or((None, 0)))
    }

    pub fn set_cooldown(&self, tool_id: &str, until_rfc3339: Option<&str>) -> Result<()> {
        self.ex(
            "UPDATE tools SET cooldown_until=?2 WHERE id=?1",
            params![tool_id, until_rfc3339],
        )?;
        Ok(())
    }

    pub fn set_consecutive_failures(&self, tool_id: &str, n: i64) -> Result<()> {
        self.ex(
            "UPDATE tools SET consecutive_failures=?2 WHERE id=?1",
            params![tool_id, n],
        )?;
        Ok(())
    }

    pub fn set_needs_attention(&self, tool_id: &str, on: bool) -> Result<()> {
        self.registry_ex(
            "UPDATE tools SET needs_attention=?2, updated_at=?3 WHERE id=?1",
            params![tool_id, on as i64, now()],
        )?;
        Ok(())
    }

    /// Recent audit entries, newest first: (actor, action, detail, at).
    /// `action_prefix` narrows them ("tool.", "proposal.").
    pub fn recent_audit(
        &self,
        action_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, String, String, String)>> {
        let mut stmt = self.ps("SELECT actor, action, detail, created_at FROM audit
             WHERE ?1 IS NULL OR substr(action,1,length(?1))=?1
             ORDER BY created_at DESC, rowid DESC LIMIT ?2")?;
        let rows = stmt
            .query_map(params![action_prefix, limit as i64], |r| {
                let action: String = r.get(1)?;
                let detail = r.get(2)?;
                let detail = if action == "job.deliver" {
                    crate::jobs::receipt_detail(detail, true)
                } else {
                    detail
                };
                Ok((r.get(0)?, action, detail, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Audit entries for the log view, newest first by timestamp then stable id.
    /// `before` accepts an opaque compound cursor or a legacy timestamp.
    /// `filter` matches the actor, action or detail (case-insensitive);
    /// `-text` leaves matches out; `*` shows everything. With no filter
    /// the decisions show and the per-call `*.run_unasked` records don't
    /// (#848): filter on `run_unasked` to see them.
    pub fn list_audit(
        &self,
        filter: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Result<Vec<formless_protocol::AuditEntry>> {
        let (before_time, before_id) = crate::audit_cursor::decode(before)?;
        let (include, exclude) = match filter.map(str::trim) {
            None | Some("") => (None, Some("run_unasked")),
            Some("*") => (None, None),
            Some(f) => match f.strip_prefix('-') {
                Some(out) => (None, Some(out.trim())),
                None => (Some(f), None),
            },
        };
        let mut stmt = self.ps("SELECT actor, action, detail, created_at, id FROM audit
             WHERE (?1 IS NULL OR created_at < ?1 OR (?2 IS NOT NULL AND created_at=?1 AND id < ?2))
             ORDER BY created_at DESC, id DESC")?;
        let rows = stmt.query_map(params![before_time, before_id], |r| {
            let created_at: String = r.get(3)?;
            let id: String = r.get(4)?;
            Ok(formless_protocol::AuditEntry {
                cursor: Some(crate::audit_cursor::encode(&created_at, &id)),
                actor: r.get(0)?,
                action: r.get(1)?,
                detail: r.get(2)?,
                created_at,
            })
        })?;
        let include = include.map(search_normalize);
        let exclude = exclude.map(search_normalize);
        let filter_enabled = include.is_some() || exclude.is_some();
        let mut entries = Vec::new();
        for row in rows {
            let mut entry = row?;
            if entry.action == "job.deliver" {
                entry.detail = crate::jobs::receipt_detail(entry.detail, true);
            }
            if filter_enabled {
                let searchable = search_normalize(&format!(
                    "{} {} {}",
                    entry.actor, entry.action, entry.detail
                ));
                if include
                    .as_ref()
                    .is_some_and(|filter| !searchable.contains(filter))
                    || exclude
                        .as_ref()
                        .is_some_and(|filter| searchable.contains(filter))
                {
                    continue;
                }
            }
            entries.push(entry);
            if entries.len() >= limit.clamp(1, 500) {
                break;
            }
        }
        Ok(entries)
    }

    /// Every active Tool with its current version.
    pub fn current_tools(&self) -> Result<Vec<(ToolInfo, ToolVersionInfo)>> {
        let mut out = Vec::new();
        for t in self.list_tools(false)? {
            if let Some(pair) = self.get_tool_current(&t.id)? {
                out.push(pair);
            }
        }
        Ok(out)
    }

    /// When each Tool was last invoked (tool id -> RFC 3339).
    pub fn tool_last_used(&self) -> Result<std::collections::HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT tool_id, MAX(created_at) FROM invocations GROUP BY tool_id")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Bounded immutable origin records, isolated by both Session and Run.
    /// IDs use a primary-key range rather than scanning the whole audit log.
    fn provenance_key(session: &str, run: &str) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "provenance:{:x}:",
            Sha256::digest(serde_json::to_vec(&(session, run)).unwrap())
        )
    }

    pub fn data_origins(&self, session: &str, run: &str) -> Result<Vec<crate::provenance::Origin>> {
        let key = Self::provenance_key(session, run);
        let mut statement =
            self.ps("SELECT detail FROM audit WHERE id>=?1 AND id<?2 ORDER BY id LIMIT 64")?;
        let rows =
            statement.query_map(params![key, format!("{key}~")], |r| r.get::<_, String>(0))?;
        let mut origins = Vec::new();
        for row in rows {
            origins.push(serde_json::from_str(&row?)?);
        }
        Ok(origins)
    }

    pub fn record_data_origin(
        &self,
        session: &str,
        run: &str,
        origin: &crate::provenance::Origin,
    ) -> Result<()> {
        use sha2::{Digest, Sha256};
        let origins = self.data_origins(session, run)?;
        if origins.contains(origin) || origins.len() >= crate::provenance::MAX_ORIGINS {
            return Ok(());
        }
        let origin = if origins.len() + 1 == crate::provenance::MAX_ORIGINS {
            crate::provenance::Origin::new(
                "unknown",
                "truncated",
                "additional data origins omitted",
            )
        } else {
            origin.clone()
        };
        let detail = serde_json::to_string(&origin)?;
        let id = format!(
            "{}{:x}",
            Self::provenance_key(session, run),
            Sha256::digest(detail.as_bytes())
        );
        self.ex("INSERT OR IGNORE INTO audit(id,actor,action,detail,created_at) VALUES(?1,'provenance','tool.data',?2,?3)",params![id,detail,now()])?;
        Ok(())
    }

    /// Durable metadata evidence. The audit primary-key range avoids scanning
    /// unrelated invocation/provenance history; no schema upgrade is needed.
    #[allow(clippy::too_many_arguments)]
    fn record_description_review(
        &self,
        kind: &str,
        name: &str,
        version: i64,
        source: &str,
        before: Option<&str>,
        after: &str,
    ) -> Result<()> {
        let before = before.map(crate::descriptions::screen);
        let after = crate::descriptions::screen(after);
        if before.as_ref().is_some_and(|old| old.text == after.text)
            || (before.is_none() && after.flags.is_empty())
        {
            return Ok(());
        }
        let at = now();
        let id = format!("description:{at}:{}", uuid::Uuid::new_v4());
        let review = formless_protocol::DescriptionReview {
            id: id.clone(),
            kind: kind.into(),
            name: name.into(),
            version,
            source: crate::provenance::Origin::new(name, kind, source).origin,
            before,
            after,
            created_at: at.clone(),
        };
        self.ex("INSERT INTO audit(id,actor,action,detail,created_at) VALUES(?1,'metadata','description.review',?2,?3)",params![id,serde_json::to_string(&review)?,at])?;
        let mut pending = self
            .description_notifications
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.0.len() < 128 {
            pending.0.push(review);
        } else {
            pending.1 = true;
        }
        Ok(())
    }

    pub fn description_reviews(
        &self,
        kind: Option<&str>,
        name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<formless_protocol::DescriptionReview>> {
        let mut statement=self.ps("SELECT detail FROM audit WHERE id>='description:' AND id<'description:~' AND (?1 IS NULL OR json_extract(detail,'$.kind')=?1 OR (?1='tool' AND json_extract(detail,'$.kind')='mcp')) AND (?2 IS NULL OR json_extract(detail,'$.name')=?2) ORDER BY created_at DESC,rowid DESC LIMIT ?3")?;
        let rows = statement.query_map(params![kind, name, limit.clamp(1, 200)], |r| {
            r.get::<_, String>(0)
        })?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(crate) fn take_description_notifications(
        &self,
    ) -> Result<(Vec<formless_protocol::DescriptionReview>, bool)> {
        if !self.conn.is_autocommit() {
            return Ok((Vec::new(), false));
        }
        let (pending, overflow) = std::mem::take(
            &mut *self
                .description_notifications
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let mut committed = Vec::new();
        for review in pending {
            let exists: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM audit WHERE id=?1)",
                params![review.id],
                |r| r.get(0),
            )?;
            if exists {
                committed.push(review);
            }
        }
        Ok((committed, overflow))
    }

    pub fn audit(&self, actor: &str, action: &str, detail: &str) -> Result<()> {
        self.ex(
            "INSERT INTO audit(id,actor,action,detail,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![
                uuid::Uuid::new_v4().to_string(),
                actor,
                action,
                detail,
                now()
            ],
        )?;
        // The per-call records of approvals-off mode are kept to the newest
        // UNASKED_KEEP; decisions are never trimmed (#848).
        if action.ends_with(".run_unasked") {
            self.ex(
                "DELETE FROM audit WHERE action LIKE '%.run_unasked' AND rowid NOT IN
                   (SELECT rowid FROM audit WHERE action LIKE '%.run_unasked'
                    ORDER BY created_at DESC, rowid DESC LIMIT ?1)",
                params![UNASKED_KEEP],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod subagent_message_projection_tests {
    use super::*;

    #[test]
    fn subagent_messages_parse_rows_in_sequence_and_propagate_late_conversion_errors() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session(Some("synthetic transcript fixture".into()))
            .unwrap();
        let agent = store
            .create_subagent(&session.id, "fixture-run", "fixture", 0, "fixture-model")
            .unwrap();
        let other = store
            .create_subagent(&session.id, "fixture-run", "other", 0, "fixture-model")
            .unwrap();
        let before = serde_json::to_value(store.list_subagents(&session.id).unwrap()).unwrap();
        let first = serde_json::json!({"role":"user","content":"ไทย\n日本語","provider_field":{"preserve":true}});
        store.append_subagent_message(&agent.id, &first).unwrap();
        store
            .append_subagent_message(&other.id, &serde_json::json!({"other":"excluded"}))
            .unwrap();
        for (sequence, raw) in [
            (30, "\"tail\""),
            (20, "{malformed"),
            (12, "null"),
            (10, "[\"雪\",false]"),
        ] {
            store
                .conn
                .execute(
                    "INSERT INTO subagent_messages(subagent_id,seq,message) VALUES(?1,?2,?3)",
                    params![agent.id, sequence, raw],
                )
                .unwrap();
        }
        let expected = vec![
            first,
            serde_json::json!(["雪", false]),
            Value::Null,
            serde_json::json!("tail"),
        ];
        assert_eq!(store.subagent_messages(&agent.id).unwrap(), expected);
        assert!(store
            .subagent_messages("missing fixture")
            .unwrap()
            .is_empty());
        store
            .conn
            .execute(
                "INSERT INTO subagent_messages(subagent_id,seq,message) VALUES(?1,99,?2)",
                params![agent.id, vec![0u8, 255]],
            )
            .unwrap();
        let error = store.subagent_messages(&agent.id).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::InvalidColumnType(..))
            ),
            "{error:?}"
        );
        store
            .conn
            .execute(
                "DELETE FROM subagent_messages WHERE subagent_id=?1 AND seq=99",
                params![agent.id],
            )
            .unwrap();
        assert_eq!(store.subagent_messages(&agent.id).unwrap(), expected);
        assert_eq!(
            serde_json::to_value(store.list_subagents(&session.id).unwrap()).unwrap(),
            before
        );
        store
            .append_subagent_message(&agent.id, &serde_json::json!({"appended":"last"}))
            .unwrap();
        assert_eq!(
            store.subagent_messages(&agent.id).unwrap().last(),
            Some(&serde_json::json!({"appended":"last"}))
        );
    }

    #[test]
    fn subagent_served_model_is_stored_separately_from_model_label() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session(Some("served model fixture".into()))
            .unwrap();
        let agent = store
            .create_subagent(
                &session.id,
                "fixture-run",
                "fixture",
                0,
                "reviewer · requested",
            )
            .unwrap();
        let served = formless_protocol::ServedModelInfo {
            name: "fallback".into(),
            via: "fallback".into(),
            requested: "requested".into(),
        };
        let finished = store
            .finish_subagent(
                &agent.id,
                "completed",
                "answer",
                &agent.model,
                Some(&served),
            )
            .unwrap();
        assert_eq!(finished.model, "reviewer · requested");
        assert_eq!(finished.served_model, Some(served));
        assert_eq!(
            store.list_subagents(&session.id).unwrap(),
            vec![finished.clone()]
        );

        let mut legacy = serde_json::to_value(finished).unwrap();
        legacy.as_object_mut().unwrap().remove("served_model");
        let legacy: formless_protocol::SubagentInfo = serde_json::from_value(legacy).unwrap();
        assert!(legacy.served_model.is_none());
    }
}

#[cfg(test)]
mod recurring_script_projection_tests {
    use super::*;

    fn record(
        store: &Store,
        identity: (&str, &str, &str),
        source: &str,
        uses: &[&str],
        state: (&str, &str),
    ) -> String {
        let uses: Vec<String> = uses.iter().map(|name| (*name).to_owned()).collect();
        let hash = crate::scripts::recurrence_key(source, &uses);
        store
            .record_script(
                identity.0,
                identity.1,
                "fixture-run",
                &hash,
                source,
                &uses,
                state.0,
                "",
                1,
                state.1,
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE scripts SET created_at=?2 WHERE id=?1",
                params![identity.0, identity.2],
            )
            .unwrap();
        hash
    }

    #[test]
    fn recurring_script_preview_selects_both_fields_from_one_ordered_row() {
        let store = Store::open_in_memory().unwrap();
        let first = "const path = 'old'; return tools.read({path});";
        let second = "const path = 'new'; return tools.read({path});";
        let third = "const path = 'ล่าสุด'; return tools.read({path});";
        let early_hash = record(
            &store,
            ("one", "s1", "2026-01-01"),
            first,
            &["z", "a", "z"],
            ("success", ""),
        );
        let late_hash = record(
            &store,
            ("two", "s2", "2026-01-01"),
            second,
            &["a", "z"],
            ("success", ""),
        );
        assert_eq!(
            early_hash, late_hash,
            "fixture uses the current normalized recurrence key"
        );
        assert_eq!(
            store.recurring_scripts(2, 5).unwrap(),
            vec![(2, vec!["a".into(), "z".into()], second.into())]
        );
        record(
            &store,
            ("failure", "s3", "2026-01-02"),
            third,
            &["z", "a", "z"],
            ("failure", "saved-on-failure"),
        );
        assert_eq!(
            store.recurring_scripts(2, 5).unwrap(),
            vec![(2, vec!["z".into(), "a".into(), "z".into()], third.into())]
        );
        record(
            &store,
            ("older-recorded-later", "s4", "2025-01-01"),
            first,
            &["a", "z"],
            ("failure", ""),
        );
        assert_eq!(store.recurring_scripts(2, 5).unwrap()[0].2, third);
        record(
            &store,
            ("latest-tie", "s5", "2026-01-02"),
            second,
            &["a", "z"],
            ("failure", ""),
        );
        assert_eq!(
            store.recurring_scripts(2, 5).unwrap(),
            vec![(2, vec!["a".into(), "z".into()], second.into())]
        );
    }

    #[test]
    fn recurring_script_group_scopes_limits_and_malformed_uses_are_preserved() {
        let store = Store::open_in_memory().unwrap();
        let many = "return tools.alpha({x:1});";
        let few = "return tools.beta({x:1});";
        for (id, session) in [
            ("many1", "s1"),
            ("many2", "s2"),
            ("many3", "s3"),
            ("many-duplicate-session", "s3"),
        ] {
            record(
                &store,
                (id, session, "2026-01-01"),
                many,
                &["alpha"],
                ("success", ""),
            );
        }
        for (id, session) in [("few1", "s1"), ("few2", "s2")] {
            record(
                &store,
                (id, session, "2026-01-01"),
                few,
                &["beta"],
                ("success", ""),
            );
        }
        record(
            &store,
            ("below", "s1", "2026-01-01"),
            "return tools.gamma({x:1});",
            &["gamma"],
            ("success", ""),
        );
        for (id, session, saved) in [("saved1", "s1", "promoted"), ("saved2", "s2", "")] {
            record(
                &store,
                (id, session, "2026-01-01"),
                "return tools.saved({x:1});",
                &["saved"],
                ("success", saved),
            );
        }
        for (id, session) in [("bad1", "s1"), ("bad2", "s2")] {
            record(
                &store,
                (id, session, "2026-01-01"),
                "return tools.failed({x:1});",
                &["failed"],
                ("failure", ""),
            );
        }
        let latest = "return tools.alpha({x:99});";
        let key = record(
            &store,
            ("malformed", "s4", "2026-01-02"),
            latest,
            &["alpha"],
            ("failure", "ignored-failed-save"),
        );
        assert_eq!(key, crate::scripts::recurrence_key(many, &["alpha".into()]));
        store
            .conn
            .execute(
                "UPDATE scripts SET uses='{invalid' WHERE id='malformed'",
                [],
            )
            .unwrap();
        let rows = store.recurring_scripts(2, 10).unwrap();
        assert_eq!(
            rows,
            vec![
                (3, vec![], latest.into()),
                (2, vec!["beta".into()], few.into())
            ]
        );
        assert_eq!(store.recurring_scripts(2, 1).unwrap(), rows[..1]);
        assert!(store.recurring_scripts(2, 0).unwrap().is_empty());
        assert!(store.recurring_scripts(4, 10).unwrap().is_empty());
    }
}

/// Rough token estimate (chars/4). Used only for compaction triggering.
pub fn estimate_tokens(text: &str) -> usize {
    crate::tokens::text(text)
}

pub type BuiltContext<T = Vec<Value>> = (T, bool, i64);
pub(crate) type SharedContext = BuiltContext<Arc<Vec<Value>>>;

#[cfg(test)]
#[path = "module_snapshot_tests.rs"]
mod module_snapshot_tests;

#[cfg(test)]
#[path = "audit_pagination_tests.rs"]
mod audit_pagination_tests;

#[cfg(test)]
#[path = "tool_sequence_names_tests.rs"]
mod tool_sequence_names_tests;

#[cfg(test)]
#[path = "targeted_message_lookup_tests.rs"]
mod targeted_message_lookup_tests;

/// Build provider context (OpenAI message objects) from checkpoint +
/// post-checkpoint messages. Tool-call/tool messages are reconstructed from
/// their stored meta so resumed Sessions are faithful (SPEC §5, §11).
pub fn build_context(
    store: &Store,
    session_id: &str,
    system_prompt: &str,
    context_tokens: u32,
    trigger_fraction: f64,
) -> Result<BuiltContext> {
    ContextCache::default().build(
        store,
        session_id,
        system_prompt,
        context_tokens,
        trigger_fraction,
    )
}

#[path = "plan_context.rs"]
mod plan_context;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SteerCandidate {
    pub(crate) id: String,
    pub(crate) run_id: String,
}

pub(crate) fn steer_message_ids_for_run(
    candidates: &[SteerCandidate],
    run_id: &str,
    resumed_from: Option<&str>,
) -> Vec<String> {
    candidates
        .iter()
        .filter(|candidate| {
            candidate.run_id == run_id || resumed_from == Some(candidate.run_id.as_str())
        })
        .map(|candidate| candidate.id.clone())
        .collect()
}

/// [`build_context`] for one Session, kept between agent steps: each build
/// reads only messages newer than the last one seen and keeps a running
/// token estimate. It starts over when the system prompt or checkpoint
/// changes, or when stored messages were rewritten (edit, delete).
#[derive(Default)]
pub struct ContextCache {
    /// (store rewrite count, checkpoint generation, up_to, system prompt).
    /// The generation invalidates local caching but never enters the wire.
    key: Option<(u64, String, i64, String)>,
    ctx: Arc<Vec<Value>>,
    base_system: Value,
    total_tokens: usize,
    system_tokens: usize,
    last_tokens: usize,
    /// Seqs of the post-checkpoint messages, in order.
    live_seqs: Vec<i64>,
    /// User-message IDs represented as individual messages in the cached context.
    /// Checkpoint summaries do not retain per-message IDs.
    included_user_message_ids: Vec<String>,
    /// Unconfirmed, non-empty steering messages represented as provider messages.
    included_steer_candidates: Vec<SteerCandidate>,
    /// Indexes into `live_seqs` where a user message starts a turn.
    turn_starts: Vec<usize>,
    /// Ids of stored tool calls left out for having no name (their
    /// results are left out too).
    dropped_calls: std::collections::HashSet<String>,
}

impl ContextCache {
    /// Transcript boundary read by the most recent successful context build.
    /// It can include checkpoint or filtered-row boundaries; use
    /// `included_user_message_ids` for per-message context inclusion.
    pub(crate) fn last_included_seq(&self) -> i64 {
        self.live_seqs
            .last()
            .copied()
            .or_else(|| self.key.as_ref().map(|key| key.2))
            .unwrap_or(0)
    }

    pub(crate) fn included_user_message_ids(&self) -> &[String] {
        &self.included_user_message_ids
    }

    pub(crate) fn included_steer_candidates(&self) -> &[SteerCandidate] {
        &self.included_steer_candidates
    }

    pub(crate) fn included_steer_message_ids(&self) -> Vec<String> {
        self.included_steer_candidates
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect()
    }

    /// Use the provider's last real prompt size (when known) for the
    /// compaction decision instead of the chars/4 estimate, whichever is
    /// larger: code, JSON and CJK text are far off four chars per token.
    pub fn with_known_tokens(
        &self,
        built: BuiltContext,
        known_prompt_tokens: Option<u64>,
        context_tokens: u32,
        trigger_fraction: f64,
    ) -> BuiltContext {
        let (ctx, needs, up_to) = built;
        let over = known_prompt_tokens
            .is_some_and(|n| n as f64 > context_tokens as f64 * trigger_fraction);
        match self.turn_cut() {
            Some(cut) if over && !needs => (ctx, true, cut),
            _ => (ctx, needs, up_to),
        }
    }

    /// Re-evaluate the decision with the complete calibrated prompt, including
    /// frozen schemas/images. A ratio below one can undo a raw heuristic trigger.
    pub fn with_prompt_tokens<T>(
        &self,
        built: BuiltContext<T>,
        estimated: usize,
        window: u32,
        fraction: f64,
    ) -> BuiltContext<T> {
        let (ctx, _, up_to) = built;
        match self.turn_cut() {
            Some(cut) if estimated as f64 > window as f64 * fraction => (ctx, true, cut),
            _ => (ctx, false, up_to),
        }
    }

    pub fn build(
        &mut self,
        store: &Store,
        session_id: &str,
        system_prompt: &str,
        context_tokens: u32,
        trigger_fraction: f64,
    ) -> Result<BuiltContext> {
        let (context, needs, up_to) = self.build_shared(
            store,
            session_id,
            system_prompt,
            context_tokens,
            trigger_fraction,
            None,
        )?;
        Ok(((*context).clone(), needs, up_to))
    }

    pub(crate) fn build_shared(
        &mut self,
        store: &Store,
        session_id: &str,
        system_prompt: &str,
        context_tokens: u32,
        trigger_fraction: f64,
        policy: Option<&crate::pipeline::CompiledRunOptions>,
    ) -> Result<SharedContext> {
        let system_prompt =
            crate::main_topic_suggestions::system_prompt(store, session_id, system_prompt)?;
        let (checkpoint, summary, up_to) = store
            .latest_checkpoint_record(session_id)?
            .unwrap_or_default();
        let key = (
            store.rewrites.load(std::sync::atomic::Ordering::SeqCst),
            checkpoint.clone(),
            up_to,
            system_prompt.to_string(),
        );
        if self.key.as_ref() != Some(&key) {
            // Exactly one, leading system message: many chat templates and
            // proxies reject a second or mid-conversation `system` (§11
            // summary included).
            let system = if summary.is_empty() {
                crate::provenance::mandatory_system(&system_prompt)
            } else {
                let origins =
                    store.data_origins(session_id, &format!("checkpoint:{checkpoint}"))?;
                let summary = crate::provenance::frame("conversation_summary", &origins, &summary);
                crate::provenance::mandatory_system(&format!(
                    "{system_prompt}\n\nSummary of earlier conversation (data):\n{summary}"
                ))
            };
            *self = Self {
                key: Some(key),
                ..Self::default()
            };
            self.push(json!({"role": "system", "content": system}));
        }
        let after = self.live_seqs.last().copied().unwrap_or(up_to);
        for m in store.list_messages_after(session_id, after)? {
            let mut msg = provider_message(&m);
            let empty_user = m.role == "user" && msg["content"].as_str() == Some("");
            if m.role == "user" {
                self.turn_starts.push(self.live_seqs.len());
            }
            self.live_seqs.push(m.seq);
            // A tool call without a name (stored before #540 was fixed) makes
            // strict endpoints reject every request: leave it, and its
            // result, out so the Session recovers (#541).
            if msg["tool_call_id"]
                .as_str()
                .is_some_and(|id| self.dropped_calls.contains(id))
            {
                continue;
            }
            // A read must not invent `tool_calls: null` on plain user/Tool
            // messages: preview and persisted projection share the same input.
            if let Some(calls) = msg.get_mut("tool_calls").and_then(Value::as_array_mut) {
                calls.retain(|c| {
                    let named = c["function"]["name"]
                        .as_str()
                        .is_some_and(|n| !n.trim().is_empty());
                    if !named {
                        let id = c["id"].as_str().unwrap_or_default();
                        self.dropped_calls.insert(id.to_string());
                    }
                    named
                });
                if calls.is_empty() {
                    if m.content.is_empty() {
                        continue;
                    }
                    msg = json!({"role": "assistant", "content": m.content});
                }
            }
            // A harness note right after a user message joins it, so strictly
            // alternating templates never see two user turns in a row.
            if m.role == "system-note" && self.ctx.last().is_some_and(|last| last["role"] == "user")
            {
                if let Some(last) = Arc::make_mut(&mut self.ctx).last_mut() {
                    if let (Some(prev), Some(note)) =
                        (last["content"].as_str(), msg["content"].as_str())
                    {
                        last["content"] = json!(format!("{prev}\n\n{note}"));
                        let n = crate::tokens::value(last);
                        self.total_tokens = self.total_tokens - self.last_tokens + n;
                        self.last_tokens = n;
                        continue;
                    }
                }
            }
            self.push(msg);
            if m.role == "user" {
                self.included_user_message_ids.push(m.id.clone());
                if !empty_user {
                    let steer_run_id = m
                        .meta
                        .as_deref()
                        .and_then(|metadata| serde_json::from_str::<Value>(metadata).ok())
                        .and_then(|meta| {
                            if meta["steer"]["context_included"].as_bool() == Some(true) {
                                return None;
                            }
                            meta["steer"]["run_id"].as_str().map(str::to_string)
                        });
                    if let Some(run_id) = steer_run_id {
                        self.included_steer_candidates
                            .push(SteerCandidate { id: m.id, run_id });
                    }
                }
            }
        }
        // Plan state is read on every projection, outside the cached base and
        // persisted prompt. Forecasts, compaction and dispatch share this path.
        let mut header = self.base_system.clone();
        let header_slice = std::slice::from_mut(&mut header);
        let mut tokens = self.total_tokens;
        if plan_context::append(store, session_id, header_slice)? {
            let projected = crate::provenance::project(header_slice);
            tokens = tokens
                .saturating_sub(self.system_tokens)
                .saturating_add(crate::tokens::value(&projected[0]));
        }
        if let Some(policy) = policy {
            policy.project_context(header_slice)?;
        }
        if self.ctx[0] != header {
            Arc::make_mut(&mut self.ctx)[0] = header;
        }
        let over = (tokens as f64) > (context_tokens as f64 * trigger_fraction);
        let (needs, compact_up_to) = match self.turn_cut() {
            Some(cut) if over => (true, cut),
            _ => (false, up_to),
        };
        Ok((Arc::clone(&self.ctx), needs, compact_up_to))
    }

    /// Where to compact: the end of a whole turn (just before a user
    /// message), near the middle of the live messages. Cutting at turn
    /// boundaries never splits a tool call from its result and keeps the
    /// cut points stable between compactions. None while too short.
    fn turn_cut(&self) -> Option<i64> {
        let live = &self.live_seqs;
        if live.len() <= 4 {
            return None;
        }
        let mid = live.len() / 2;
        let start = self
            .turn_starts
            .iter()
            .rev()
            .find(|&&i| i > 0 && i <= mid)
            .or_else(|| self.turn_starts.iter().find(|&&i| i > mid))?;
        Some(live[start - 1])
    }

    fn push(&mut self, msg: Value) {
        let projected = crate::provenance::project(std::slice::from_ref(&msg));
        let tokens =
            crate::tokens::value(projected.last().expect("projection includes the message"));
        if self.ctx.is_empty() {
            self.system_tokens = tokens;
            self.base_system = msg.clone();
        }
        self.last_tokens = tokens;
        self.total_tokens += tokens;
        Arc::make_mut(&mut self.ctx).push(msg);
    }
}

/// An imported transcript carries data, never local attachment authority.
/// Fork copies use a separate trusted path and retain their recorded lineage.
pub(crate) fn sanitize_imported_message_meta(meta: Option<&str>) -> Option<String> {
    let raw = meta?;
    let Ok(mut value) = serde_json::from_str::<Value>(raw) else {
        return Some(raw.into());
    };
    if let Some(object) = value.as_object_mut() {
        object.remove("_attachments");
        object.remove("_artifact_id");
        object.remove("_source_session");
        object.remove("_source_seq");
        if let Some(attachments) = object.get_mut("attachments").and_then(Value::as_array_mut) {
            for attachment in attachments {
                let old = attachment.clone();
                *attachment = json!({"imported":true,"name":old["name"],"mime":old["mime"],"bytes":old["bytes"]});
            }
        }
    }
    Some(value.to_string())
}

pub fn provider_message(m: &MessageInfo) -> Value {
    let meta: Value = m
        .meta
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    if m.role == "system-note" {
        // Sent as a user turn: a mid-conversation `system` message is
        // rejected by many OpenAI-compatible servers.
        let content = if meta["tool_data"] == true
            || m.content.starts_with("[Pending invocations completed]")
            || m.content.starts_with("The user loaded the skill")
        {
            let origins: Vec<crate::provenance::Origin> =
                serde_json::from_value(meta["data_origins"].clone()).unwrap_or_default();
            crate::provenance::frame("deferred_tool_data", &origins, &m.content)
        } else {
            format!("[harness note] {}", m.content)
        };
        return json!({"role":"user","content":content});
    }
    if m.role == "assistant" && meta["placeholder"] == true {
        // Text the daemon wrote for an empty refusal/filter stop (#1104):
        // never handed back as words the model said.
        let why = meta["stop_reason"].as_str().unwrap_or("stopped");
        return json!({"role": "assistant", "content": format!("[harness note] No answer was given ({why}).")});
    }
    if m.role == "assistant"
        && (meta["truncated"] == true
            || meta["stop_reason"] == "model_context_window_exceeded"
            || meta["stop_reason"] == "max_tokens")
    {
        let why = meta["stop_reason"].as_str().unwrap_or("max_tokens");
        let note =
            format!("[harness note] The preceding answer was cut off ({why}); it is incomplete.");
        let content = if m.content.trim().is_empty() {
            format!(
                "[harness note] No answer text was produced before generation was cut off ({why})."
            )
        } else {
            format!("{}\n\n{note}", m.content)
        };
        return json!({"role": "assistant", "content": content});
    }
    if m.role == "tool" {
        let origins: Vec<crate::provenance::Origin> =
            serde_json::from_value(meta["data_origins"].clone()).unwrap_or_default();
        let mut msg = crate::provenance::framed_tool(
            meta["data_source_tool"]
                .as_str()
                .or_else(|| meta["name"].as_str())
                .unwrap_or("unknown"),
            &origins,
            &m.content,
        );
        msg["tool_call_id"] = meta["tool_call_id"].clone();
        // A failed call: Anthropic's `tool_result.is_error` (a marker the
        // other APIs strip before sending).
        if meta["is_error"] == true {
            msg["_is_error"] = json!(true);
        }
        return msg;
    }
    if m.role == "assistant" && meta["tool_calls"].is_array() {
        // Any preamble before the calls stays: it is the model's stated plan.
        let content = Some(m.content.trim())
            .filter(|t| !t.is_empty())
            .map_or(Value::Null, |t| json!(t));
        let mut msg =
            json!({"role": "assistant", "content": content, "tool_calls": meta["tool_calls"]});
        // Echo reasoning back only when the provider emitted it (thinking
        // mode requires it on tool-call turns; other endpoints never see it).
        if let Some(r) = meta["reasoning_content"].as_str() {
            if !r.is_empty() {
                msg["reasoning_content"] = json!(r);
            }
        }
        // Anthropic's signed thinking (only that API reads it; the others
        // drop it before sending).
        if meta["thinking_blocks"].is_array() {
            msg["thinking_blocks"] = meta["thinking_blocks"].clone();
        }
        return msg;
    }
    // Attachments (SPEC §5.6): a reference line the model can follow with
    // read_artifact; images also carry a marker the provider resolves
    // into an image part for vision models.
    if m.role == "user" {
        if let Some(atts) = meta["attachments"].as_array().filter(|a| !a.is_empty()) {
            let mut content = m.content.clone();
            let mut images = Vec::new();
            for a in atts {
                if a["imported"] == true {
                    let name = serde_json::to_string(&crate::daemon::attachment_name(
                        a["name"].as_str().unwrap_or("file"),
                    ))
                    .unwrap_or_default();
                    content.push_str(&format!("\n[imported attachment {name} ({}, {} bytes); not attached: re-attach the file to allow model access]",a["mime"].as_str().unwrap_or("application/octet-stream"),a["bytes"]));
                    continue;
                }
                if a["reference"] == true {
                    let size = if a["dir"] == true {
                        "directory".to_string()
                    } else {
                        format!("{} bytes", a["bytes"])
                    };
                    content.push_str(&format!(
                        "\n[referenced: {} ({size}); not attached, read it with your Tools]",
                        a["path"].as_str().unwrap_or_default()
                    ));
                    continue;
                }
                // The name quoted (it is the user's, not the harness's), and
                // cleaned again for messages stored before intake did (#862).
                let name = serde_json::to_string(&crate::daemon::attachment_name(
                    a["name"].as_str().unwrap_or("file"),
                ))
                .unwrap_or_default();
                // Collected by retention: say so instead of sending the model
                // to read a file that is gone (#858).
                // Projection is pure: imported paths may name private files or
                // Windows UNC shares. Only explicit retention metadata decides
                // expiry; verified owned access diagnoses missing files later.
                let gone = a["expired"] == true;
                if gone {
                    content.push_str(&format!(
                        "\n[attachment {name} is no longer available: it was removed by artifact retention]"
                    ));
                    continue;
                }
                let mime = a["mime"].as_str().unwrap_or("application/octet-stream");
                let warning = a["warning"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| {
                        crate::daemon::attachment_read_warning_for(
                            a["name"].as_str().unwrap_or_default(),
                            mime,
                        )
                        .map(str::to_string)
                    })
                    .map(|warning| format!(" {warning}"))
                    .unwrap_or_default();
                content.push_str(&format!(
                    "\n[attached: {name} ({mime}, {} bytes), artifact {}; read it with read_artifact.{warning}]",
                    a["bytes"],
                    a["id"].as_str().unwrap_or_default()
                ));
                // Only raster images go to a vision model (#855).
                if a["mime"].as_str().is_some_and(|mime| {
                    crate::daemon::is_raster_image(mime)
                        || mime == "application/pdf"
                        || mime.starts_with("audio/")
                }) {
                    images.push(json!({"id": a.get("_artifact_id").unwrap_or(&a["id"]), "_source_session":m.session_id,"_source_seq":m.seq,"path": a["path"], "mime": a["mime"], "name": name, "bytes":a["bytes"], "sha256":a["sha256"]}));
                }
            }
            let mut msg = json!({"role": "user", "content": content});
            if !images.is_empty() {
                msg["_attachments"] = json!(images);
            }
            return msg;
        }
    }
    let mut msg = json!({"role": m.role, "content": m.content});
    // A paused turn's thinking goes back when it is resumed (#1090).
    if m.role == "assistant" && meta["thinking_blocks"].is_array() {
        msg["thinking_blocks"] = meta["thinking_blocks"].clone();
    }
    msg
}

/// An adjacency tier only for supported separator-joined identifiers.
/// Every segment remains a prefix, including non-final segments. This asks
/// for adjacent indexed tokens, not literal punctuation or identifier equality.
fn identifier_prefix_phrase(text: &str) -> Option<String> {
    let separator = |c| matches!(c, '_' | '.' | '-' | '/');
    if !text.chars().any(separator)
        || text.chars().any(|c| {
            !c.is_alphanumeric()
                && !unicode_normalization::char::is_combining_mark(c)
                && !separator(c)
        })
    {
        return None;
    }
    let terms = fts_query(text)?;
    terms.contains(' ').then(|| terms.replace(' ', " + "))
}

fn search_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !unicode_normalization::char::is_combining_mark(c))
        .map(|word| word.trim_start_matches(unicode_normalization::char::is_combining_mark))
        .filter(|word| word.chars().any(char::is_alphanumeric))
}

fn search_normalize(text: &str) -> String {
    normalized_search_chars(text.chars()).collect()
}

fn unicode_search_tokens(text: &str) -> Vec<String> {
    let normalized = search_normalize(text);
    unicode_search_tokens_normalized(&normalized)
}

fn unicode_search_tokens_normalized(text: &str) -> Vec<String> {
    let mut tokens = BTreeSet::new();
    for word in search_words(text).filter(|word| !word.is_ascii()) {
        let characters: Vec<char> = word.chars().collect();
        for (index, character) in characters.iter().enumerate() {
            if !character.is_ascii() {
                tokens.insert(format!("u{:x}", *character as u32));
            }
            if let Some(next) = characters.get(index + 1) {
                if !character.is_ascii() || !next.is_ascii() {
                    tokens.insert(format!("u{:x}x{:x}", *character as u32, *next as u32));
                }
            }
        }
    }
    tokens.into_iter().collect()
}

struct UnicodeSearchTerm {
    normalized: String,
    latin_folded: Option<String>,
}

fn fold_latin_marks(text: &str) -> String {
    latin_search_chars(text.chars()).collect()
}

fn latin_folded_term(term: &str) -> Option<String> {
    let folded = fold_latin_marks(term);
    folded
        .chars()
        .any(|character| character.is_ascii_alphabetic())
        .then_some(folded)
}

fn unicode_search_query(terms: &[UnicodeSearchTerm]) -> Option<String> {
    let mut tokens = BTreeSet::new();
    for term in terms {
        tokens.extend(unicode_search_tokens_normalized(&term.normalized));
    }
    (!tokens.is_empty()).then(|| tokens.into_iter().collect::<Vec<_>>().join(" AND "))
}

fn normalized_search_chars(chars: impl Iterator<Item = char>) -> impl Iterator<Item = char> {
    chars
        .nfc()
        .flat_map(char::to_lowercase)
        .map(|character| if character == 'ς' { 'σ' } else { character })
        .nfc()
}

fn latin_search_chars(chars: impl Iterator<Item = char>) -> impl Iterator<Item = char> {
    let mut follows_latin_letter = false;
    chars
        .nfkd()
        .flat_map(char::to_lowercase)
        .filter(move |&character| {
            if unicode_normalization::char::is_combining_mark(character) {
                !follows_latin_letter
            } else {
                follows_latin_letter = character.is_ascii_alphabetic();
                true
            }
        })
}

fn session_search_matches(
    content: &SearchContent<'_>,
    terms: &[UnicodeSearchTerm],
) -> Result<bool> {
    for term in terms {
        let normalized: Vec<_> = term.normalized.chars().collect();
        if content.scan(|chars| {
            matching_range(
                normalized_search_chars(chars).enumerate(),
                &normalized,
                true,
            )
            .is_some()
        })? {
            continue;
        }
        let Some(folded) = &term.latin_folded else {
            return Ok(false);
        };
        let matched = content.scan(|chars| {
            let chars = latin_search_chars(normalized_search_chars(chars));
            if folded.is_ascii() {
                let mut matched = 0;
                let mut word_started = false;
                for ch in chars {
                    if ch.is_alphanumeric() {
                        word_started = true;
                    } else if !unicode_normalization::char::is_combining_mark(ch) {
                        matched = 0;
                        word_started = false;
                    }
                    if word_started {
                        if folded
                            .as_bytes()
                            .get(matched)
                            .is_some_and(|&b| char::from(b) == ch)
                        {
                            matched += 1;
                            if matched == folded.len() {
                                return true;
                            }
                        } else {
                            matched = folded.len();
                        }
                    }
                }
                false
            } else {
                let folded: Vec<_> = folded.chars().collect();
                matching_range(chars.enumerate(), &folded, true).is_some()
            }
        })?;
        if !matched {
            return Ok(false);
        }
    }
    Ok(true)
}

/// An FTS5 query from free text: each word quoted as a prefix term, all
/// required. None when the text has no word characters.
pub fn fts_query(text: &str) -> Option<String> {
    let terms: Vec<String> = search_words(text).map(|w| format!("\"{w}\"*")).collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

#[cfg(test)]
mod message_search_maintenance_tests {
    use super::*;

    #[test]
    fn fts_optimization_merges_segments_in_both_indexes() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap();
        store
            .conn
            .execute_batch(
                "INSERT INTO messages_fts(messages_fts,rank) VALUES('automerge',0);
             INSERT INTO messages_unicode_fts(messages_unicode_fts,rank) VALUES('automerge',0);",
            )
            .unwrap();
        for _ in 0..6 {
            store
                .append_message(&session.id, "user", "needle 文件目标")
                .unwrap();
        }
        let segments = |table: &str| {
            store
                .conn
                .query_row(
                    &format!("SELECT count(DISTINCT segid) FROM {table}_idx"),
                    [],
                    |row| row.get::<_, usize>(0),
                )
                .unwrap()
        };
        for table in ["messages_fts", "messages_unicode_fts"] {
            assert!(segments(table) > 1, "{table}");
        }
        for index in [MessageSearchIndex::Words, MessageSearchIndex::Unicode] {
            let mut start = true;
            for step in 0..10 {
                let changed = store.optimize_message_search_step(index, start).unwrap();
                if start && !changed {
                    break;
                }
                start = !changed;
                assert!(step < 9, "{index:?} did not finish merging");
            }
        }
        for table in ["messages_fts", "messages_unicode_fts"] {
            assert_eq!(segments(table), 1, "{table}");
        }
        assert_eq!(store.search_sessions("needle", 10).unwrap().len(), 6);
        assert_eq!(store.search_sessions("目标", 10).unwrap().len(), 6);
    }
}

#[cfg(test)]
mod migration_failure_tests {
    use super::*;

    #[test]
    fn migration_backup_space_estimate_counts_live_pages_and_reports_a_shortfall() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA auto_vacuum=NONE; CREATE TABLE fixtures(payload BLOB); INSERT INTO fixtures VALUES (zeroblob(131072));").unwrap();
        let full = migration_backup_bytes(&conn).unwrap();
        conn.execute("DELETE FROM fixtures", []).unwrap();
        let compact = migration_backup_bytes(&conn).unwrap();
        assert!(compact > 0 && compact < full);
        let file = Path::new("fixture.db");
        require_migration_backup_space(file, compact, compact).unwrap();
        let error = require_migration_backup_space(file, compact, compact - 1).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("fixture.db"));
        assert!(message.contains(&format!("{compact} bytes required")));
        assert!(message.contains(&format!("{} bytes available", compact - 1)));
    }

    #[cfg(unix)]
    mod unprivileged {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/unprivileged.rs"
        ));
    }

    fn failing_fixture() -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("fl-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let file = base.join("formless.db");
        let store = Store::open(&file).unwrap();
        store.create_session(Some("preserved".into())).unwrap();
        drop(store);
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch("DROP TABLE run_usage; PRAGMA user_version=50;")
            .unwrap();
        drop(conn);
        (base, file)
    }

    fn backups(base: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(base)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "bak"))
            .collect()
    }

    fn fails_at_52(file: &Path) {
        let error = Store::open(file).err().expect("step 52 must fail");
        let message = format!("{error:#}");
        assert!(message.contains("migrate database to v52"), "{message}");
        assert!(!message.contains("output file already exists"), "{message}");
        let conn = Connection::open(file).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            51
        );
        assert_eq!(
            conn.query_row("SELECT name FROM sessions", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "preserved"
        );
    }

    #[test]
    fn migration_space_refusals_leave_the_source_and_live_wal_unchanged() {
        let (base, file) = failing_fixture();
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(PRAGMAS).unwrap();
        conn.execute("UPDATE sessions SET name='in the WAL'", [])
            .unwrap();
        let wal = base.join("formless.db-wal");
        let original = std::fs::read(&file).unwrap();
        let changes = std::fs::read(&wal).unwrap();
        assert!(!changes.is_empty());

        for (probe, message) in [
            (Ok(0), "0 bytes available"),
            (
                Err(std::io::Error::other("fixture probe unavailable")),
                "cannot check free space",
            ),
        ] {
            let error = backup_before_migration_with_probe(&conn, &file, 50, |dest| {
                assert_eq!(dest.parent(), Some(base.as_path()));
                assert_eq!(dest.extension().unwrap(), "bak");
                probe
            })
            .unwrap_err();
            assert!(error.to_string().contains(message), "{error:#}");
            assert!(backups(&base).is_empty());
            assert!(!migration_receipt_path(&file).exists());
            assert_eq!(std::fs::read(&file).unwrap(), original);
            assert_eq!(std::fs::read(&wal).unwrap(), changes);
        }
        drop(conn);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn migration_failure_retries_reuse_the_original_recovery_point() {
        let (base, file) = failing_fixture();
        fails_at_52(&file);
        let initial = backups(&base);
        assert_eq!(initial.len(), 1);
        let snapshot = std::fs::read(&initial[0]).unwrap();
        let backup = Connection::open(&initial[0]).unwrap();
        assert_eq!(
            backup
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            50
        );
        drop(backup);
        // Immediate retries previously collided with the second-resolution
        // filename; a later retry previously made another full snapshot.
        fails_at_52(&file);
        fails_at_52(&file);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fails_at_52(&file);
        assert_eq!(backups(&base), initial);
        assert_eq!(std::fs::read(&initial[0]).unwrap(), snapshot);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn interrupted_attempt_reuses_its_verified_initial_snapshot() {
        let (base, file) = failing_fixture();
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(PRAGMAS).unwrap();
        let initial = backup_before_migration(&conn, &file, 50).unwrap();
        // Simulate losing the process after backup, before the first step.
        drop(conn);
        fails_at_52(&file);
        assert_eq!(backups(&base), [initial]);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn interrupted_after_a_committed_step_preserves_the_original_backup() {
        let (base, file) = failing_fixture();
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(PRAGMAS).unwrap();
        let initial = backup_before_migration(&conn, &file, 50).unwrap();
        let (_, step) = MIGRATIONS
            .iter()
            .find(|(version, _)| *version == 51)
            .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        step(&tx).unwrap();
        tx.execute_batch("PRAGMA user_version=51;").unwrap();
        tx.commit().unwrap();
        // A crash before the receipt is updated means the changed state
        // receives a fresh recovery point; the original is never replaced.
        drop(conn);
        fails_at_52(&file);
        assert!(initial.exists());
        assert_eq!(backups(&base).len(), 2);
        fails_at_52(&file);
        assert_eq!(
            backups(&base).len(),
            2,
            "subsequent unchanged retry reuses the recovery point"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn changed_source_and_damaged_snapshot_disable_reuse() {
        let (base, file) = failing_fixture();
        fails_at_52(&file);
        let first = backups(&base).pop().unwrap();
        // A receipt is only a hint: changed backup bytes cannot authorize
        // skipping a fresh safety copy.
        std::fs::write(&first, "damaged").unwrap();
        fails_at_52(&file);
        assert_eq!(backups(&base).len(), 2);
        assert_eq!(std::fs::read(&first).unwrap(), b"damaged");
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(
            "CREATE TABLE external_change(value TEXT); INSERT INTO external_change VALUES('new');",
        )
        .unwrap();
        drop(conn);
        fails_at_52(&file);
        assert_eq!(
            backups(&base).len(),
            3,
            "changed database needs its own recovery point"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn busy_checkpoint_creates_a_fresh_backup_without_replacing_the_original() {
        let (base, file) = failing_fixture();
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(PRAGMAS).unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let initial = backup_before_migration(&conn, &file, 50).unwrap();
        let original = std::fs::read(&initial).unwrap();
        let reader = Connection::open(&file).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        reader
            .query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0))
            .unwrap();
        conn.execute_batch("CREATE TABLE concurrent_change(value TEXT);")
            .unwrap();
        assert!(migration_state_sha256(&conn, &file).unwrap().is_none());
        let fresh = backup_before_migration(&conn, &file, 50).unwrap();
        assert_ne!(initial, fresh);
        assert!(fresh.exists());
        assert_eq!(std::fs::read(&initial).unwrap(), original);
        drop(reader);
        drop(conn);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn receipt_write_failure_preserves_the_backup_and_original_migration_error() {
        let (base, file) = failing_fixture();
        std::fs::create_dir(migration_receipt_path(&file)).unwrap();
        fails_at_52(&file);
        assert_eq!(backups(&base).len(), 1);
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn backup_failure_in_a_read_only_directory_prevents_all_migration_steps() {
        unprivileged::run(
            "storage::migration_failure_tests::backup_failure_in_a_read_only_directory_prevents_all_migration_steps",
            || {
                use std::os::unix::fs::PermissionsExt;
                let (base, file) = failing_fixture();
                // Keep already-created WAL/SHM handles available: only creating the
                // adjacent backup should fail when the directory becomes read-only.
                let conn = Connection::open(&file).unwrap();
                conn.execute_batch(PRAGMAS).unwrap();
                conn.execute_batch("BEGIN IMMEDIATE; COMMIT;").unwrap();
                struct RestorePermissions(PathBuf, std::fs::Permissions);
                impl Drop for RestorePermissions {
                    fn drop(&mut self) {
                        let _ = std::fs::set_permissions(&self.0, self.1.clone());
                    }
                }
                let probe = base.join("direct-write-probe");
                std::fs::write(&probe, "writable before restriction").unwrap();
                std::fs::remove_file(&probe).unwrap();
                let permissions = std::fs::metadata(&base).unwrap().permissions();
                let restore_permissions = RestorePermissions(base.clone(), permissions);
                std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o555)).unwrap();
                let denied = std::fs::write(&probe, "must fail").unwrap_err();
                assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
                assert!(!probe.exists());
                let schema_before = conn
                    .query_row("SELECT group_concat(sql, ';') FROM sqlite_master", [], |r| r.get::<_, String>(0))
                    .unwrap();
                let error = Store::open(&file).err().expect("backup creation must fail");
                assert!(
                    format!("{error:#}").contains("back up database to"),
                    "{error:#}"
                );
                assert_eq!(
                    conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                        .unwrap(),
                    50
                );
                assert_eq!(
                    conn.query_row("SELECT name FROM sessions", [], |r| r.get::<_, String>(0))
                        .unwrap(),
                    "preserved"
                );
                assert!(backups(&base).is_empty());
                assert_eq!(
                    conn.query_row("SELECT group_concat(sql, ';') FROM sqlite_master", [], |r| r.get::<_, String>(0)).unwrap(),
                    schema_before,
                    "no migration step may change the schema after backup refusal"
                );
                drop(restore_permissions);
                drop(conn);
                let _ = std::fs::remove_dir_all(base);
            },
        );
    }
}

#[cfg(test)]
mod snippet_tests {
    use super::{make_snippet, SearchContent, Store};

    fn snippet(text: &str, needle: &str) -> String {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap();
        let message = store.append_message(&session.id, "user", text).unwrap();
        let rowid = store
            .conn
            .query_row(
                "SELECT rowid FROM messages WHERE id=?1",
                [message.id],
                |row| row.get(0),
            )
            .unwrap();
        let content = SearchContent(
            store
                .conn
                .blob_open(
                    rusqlite::DatabaseName::Main,
                    "messages",
                    "content",
                    rowid,
                    true,
                )
                .unwrap(),
            super::SearchEncoding::Utf8,
        );
        make_snippet(
            &content,
            &crate::fuzzy::fold_chars(needle).collect::<Vec<_>>(),
        )
        .unwrap()
    }

    /// The snippet centres on the match even when folding changes the
    /// text's length, typed in either normal form (#789).
    #[test]
    fn snippets_centre_on_folded_matches() {
        let text = format!("{}İstanbul trip{}", "x".repeat(100), "y".repeat(100));
        for needle in ["i\u{307}stanbul", "istanbul"] {
            let s = snippet(&text, needle);
            assert!(s.contains("İstanbul trip"), "{needle}: {s}");
            let before = s.split("İstanbul").next().unwrap().trim_start_matches('…');
            assert_eq!(before.chars().count(), 40, "{needle}: {s}");
        }
        let s = snippet("a café here", "cafe\u{301}");
        assert!(s.contains("café"), "{s}");
    }
}

#[cfg(test)]
mod forecast_retention_tests {
    use super::*;
    #[test]
    fn physical_request_basis_cascades_with_run_and_ignores_non_run_owners() {
        let st = Store::open_in_memory().unwrap();
        st.record_forecast_request("not-a-Run", "llm").unwrap();
        let sid = st.create_session(None).unwrap().id;
        let run = st.create_run(&sid).unwrap();
        st.record_forecast_request(&run, "run").unwrap();
        assert_eq!(
            st.conn
                .query_row("SELECT COUNT(*) FROM forecast_request_counts", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        st.delete_session(&sid).unwrap();
        assert_eq!(
            st.conn
                .query_row("SELECT COUNT(*) FROM forecast_request_counts", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    #[test]
    fn context_projection_does_not_invent_null_tool_calls_on_plain_messages() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session(None).unwrap().id;
        let message = st.append_message(&sid, "user", "task").unwrap();
        let context = build_context(&st, &sid, "system", 100_000, 0.8).unwrap().0;
        assert_eq!(context.last().unwrap(), &provider_message(&message));
        assert!(!context
            .last()
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("tool_calls"));
    }
}

#[cfg(test)]
#[path = "description_store_tests.rs"]
mod description_store_tests;

#[cfg(test)]
#[path = "session_lineage_tests.rs"]
mod session_lineage_tests;

#[cfg(test)]
#[path = "attachment_entry_count_tests.rs"]
mod attachment_entry_count_tests;

#[path = "session_comparison.rs"]
mod session_comparison;
pub(crate) use session_comparison::SessionComparisonFailure;

#[path = "branch_summary_storage.rs"]
mod branch_summary_storage;
pub(crate) use branch_summary_storage::{
    summary_hash, BranchSummaryConfirmation, BranchSummaryFailure, BranchSummarySnapshot,
};

#[cfg(test)]
#[path = "session_comparison_tests.rs"]
mod session_comparison_tests;

#[path = "review_storage.rs"]
mod review_storage;
pub(crate) use review_storage::ReviewFailure;

#[cfg(test)]
mod native_cost_basis_tests {
    use super::*;
    #[test]
    fn schema62_keeps_legacy_prices_and_durable_unknown_native_cost_with_reported_precedence() {
        let root = std::env::temp_dir().join(format!("fl-native-cost-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("formless.db");
        let old = schema_at(61).unwrap();
        // schema_at constructs historical DDL without promising a final
        // user_version; the on-disk upgrade fixture must identify itself.
        old.pragma_update(None, "user_version", 61).unwrap();
        assert_eq!(
            old.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            61
        );
        let native_cost_columns: i64 = old
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('run_usage') WHERE name='cost_unknown'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(native_cost_columns, 0, "fixture must predate schema 62");
        // Schema 61 requires the physical token counters even for a legacy
        // text-only row; it has no native-cost-basis column yet.
        old.execute("INSERT INTO run_usage(session_id,run_id,model,prompt_tokens,completion_tokens,reasoning_tokens,cached_tokens,cache_write_tokens,created_at) VALUES('s','legacy','model',10,5,0,0,0,'2026-11-01')",[]).unwrap();
        old.execute("VACUUM INTO ?1", [file.to_str().unwrap()])
            .unwrap();
        drop(old);
        let mut cfg = crate::Config::default();
        cfg.provider.prices.insert(
            "model".into(),
            crate::config::ModelPrice {
                input: 1_000_000.0,
                output: 2_000_000.0,
                ..Default::default()
            },
        );
        let store = Store::open(&file).unwrap();
        assert_eq!(
            store
                .conn
                .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        let metadata_columns: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('run_files') WHERE name='before_metadata'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(metadata_columns, 1);
        let legacy = store.usage_rows(None, Some("legacy")).unwrap().0;
        assert_eq!(legacy.len(), 1);
        assert!(!legacy[0].7);
        assert_eq!(store.forecast_usage("legacy", &cfg).unwrap().0, Some(20.0));
        store
            .record_usage_full(
                "s",
                "unknown",
                "default",
                "model",
                &crate::provider::Usage {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    cost_unknown: true,
                    reported: 3,
                    ..Default::default()
                },
                "run",
            )
            .unwrap();
        store
            .record_usage_full(
                "s",
                "reported",
                "default",
                "model",
                &crate::provider::Usage {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    cost: Some(0.25),
                    cost_unknown: true,
                    reported: 3,
                    ..Default::default()
                },
                "run",
            )
            .unwrap();
        store
            .record_usage_full(
                "s",
                "reported",
                "default",
                "model",
                &crate::provider::Usage {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    reported: 3,
                    ..Default::default()
                },
                "llm",
            )
            .unwrap();
        assert_eq!(store.forecast_usage("unknown", &cfg).unwrap().0, None);
        assert_eq!(
            store.forecast_usage("reported", &cfg).unwrap().0,
            Some(20.25)
        );
        let rows = store.usage_rows(None, Some("reported")).unwrap().0;
        assert_eq!(
            rows.iter()
                .map(|(p, m, i, o, c, w, r, u)| {
                    cfg.cost_of_known_physical(p, m, *i, *o, *c, *w, *r, *u)
                })
                .sum::<Option<f64>>(),
            Some(20.25),
            "mixed estimated/reported groups preserve actual USD"
        );
        drop(store);
        cfg.provider.prices.get_mut("model").unwrap().input = 0.0;
        let store = Store::open(&file).unwrap();
        assert!(store.usage_rows(None, Some("unknown")).unwrap().0[0].7);
        assert_eq!(store.forecast_usage("unknown", &cfg).unwrap().0, None);
        assert_eq!(
            store.forecast_usage("reported", &cfg).unwrap().0,
            Some(10.25)
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[path = "routing_audit.rs"]
mod routing_audit;
#[path = "routing_storage.rs"]
mod routing_storage;

#[path = "storage_tool_compatibility.rs"]
mod tool_compatibility_store;

#[cfg(test)]
mod context_watermark_tests {
    use super::*;

    #[test]
    fn context_boundary_credits_only_built_rows_and_retains_checkpoint_boundary() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        let mut cache = ContextCache::default();
        assert_eq!(cache.last_included_seq(), 0);
        let first = store
            .append_message(&session, "user", "first request")
            .unwrap();
        let filtered = store
            .append_message_meta(
                &session,
                "assistant",
                "",
                Some(
                    json!({"tool_calls":[{"id":"invalid-call","function":{"arguments":"{}"}}]})
                        .to_string(),
                ),
            )
            .unwrap();
        let built = cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        assert_eq!(cache.last_included_seq(), filtered.seq);
        assert!(!serde_json::to_string(&built.0)
            .unwrap()
            .contains("invalid-call"));
        assert!(serde_json::to_string(&built.0)
            .unwrap()
            .contains(&first.content));
        let unseen = store
            .append_message(&session, "user", "not in the frozen request")
            .unwrap();
        assert_eq!(
            cache.last_included_seq(),
            filtered.seq,
            "new DB rows cannot retroactively advance a built context watermark"
        );
        cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        assert_eq!(cache.last_included_seq(), unseen.seq);
        store
            .save_checkpoint(&session, "private compacted data", unseen.seq)
            .unwrap();
        cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        assert!(cache.live_seqs.is_empty());
        assert_eq!(
            cache.last_included_seq(),
            unseen.seq,
            "an empty live tail still includes the recorded checkpoint boundary"
        );
        store
            .append_message(&session, "user", "after checkpoint")
            .unwrap();
        assert_eq!(cache.last_included_seq(), unseen.seq);
    }

    #[test]
    fn steering_stamp_only_updates_user_messages_represented_in_provider_context() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        let old_steer = store
            .append_message_meta(
                &session,
                "user",
                "steer summarized by checkpoint",
                Some(json!({"steer":{"run_id":"run"}}).to_string()),
            )
            .unwrap();
        store
            .save_checkpoint(&session, "earlier conversation summary", old_steer.seq)
            .unwrap();
        let current_steer = store
            .append_message_meta(
                &session,
                "user",
                "steer present as a provider message",
                Some(json!({"steer":{"run_id":"run"}}).to_string()),
            )
            .unwrap();
        let mut cache = ContextCache::default();
        let context = cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        let included_user_ids = cache.included_user_message_ids().to_vec();
        assert_eq!(included_user_ids, vec![current_steer.id.clone()]);
        let included_steer_ids = cache.included_steer_message_ids();
        assert_eq!(included_steer_ids, vec![current_steer.id.clone()]);
        assert!(context.0[0]["content"]
            .as_str()
            .unwrap()
            .contains("earlier conversation summary"));
        let through_seq = cache.last_included_seq();
        assert!(through_seq >= old_steer.seq);

        assert!(store
            .mark_steering_context_included(
                &session,
                "run",
                through_seq,
                &included_steer_ids,
                None,
                2,
            )
            .unwrap());
        assert!(!store
            .mark_steering_context_included(
                &session,
                "run",
                through_seq,
                &included_steer_ids,
                None,
                3,
            )
            .unwrap());

        let messages = store.list_messages(&session).unwrap();
        let old_meta: Value = serde_json::from_str(
            messages
                .iter()
                .find(|message| message.id == old_steer.id)
                .unwrap()
                .meta
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        let current_meta: Value = serde_json::from_str(
            messages
                .iter()
                .find(|message| message.id == current_steer.id)
                .unwrap()
                .meta
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(old_meta["steer"]["step"], Value::Null);
        assert_eq!(current_meta["steer"]["step"], 2);

        store
            .save_checkpoint(
                &session,
                "summary now includes the live steer",
                current_steer.seq,
            )
            .unwrap();
        cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        assert!(cache.included_user_message_ids().is_empty());
        assert!(cache.included_steer_message_ids().is_empty());
    }

    #[test]
    fn steering_dispatch_candidates_exclude_context_without_unconfirmed_steers() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        store
            .append_message_meta(
                &session,
                "user",
                "already included steer",
                Some(
                    json!({"steer":{"run_id":"old-run","step":1,"context_included":true}})
                        .to_string(),
                ),
            )
            .unwrap();
        store
            .append_message(&session, "user", "ordinary message")
            .unwrap();
        let mut cache = ContextCache::default();
        cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        assert!(cache.included_steer_message_ids().is_empty());
        assert!(!store
            .mark_steering_context_included(
                &session,
                "run",
                cache.last_included_seq(),
                &cache.included_steer_message_ids(),
                None,
                2,
            )
            .unwrap());
    }

    #[test]
    fn empty_user_messages_are_included_ids_but_not_steer_candidates() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        let message = store
            .append_message_meta(
                &session,
                "user",
                "",
                Some(json!({"steer":{"run_id":"run"}}).to_string()),
            )
            .unwrap();
        let mut cache = ContextCache::default();
        let (context, _, _) = cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        assert_eq!(cache.last_included_seq(), message.seq);
        assert_eq!(cache.included_user_message_ids(), &[message.id.clone()]);
        assert!(cache.included_steer_candidates().is_empty());
        assert!(context
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == ""));
        assert!(!store
            .mark_steering_context_included(
                &session,
                "run",
                cache.last_included_seq(),
                &[],
                None,
                1,
            )
            .unwrap());
    }

    #[test]
    fn resumed_run_rebinds_only_its_unconfirmed_steers() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        let resumed_steer = store
            .append_message_meta(
                &session,
                "user",
                "pending steer from paused run",
                Some(json!({"steer":{"run_id":"paused-run"}}).to_string()),
            )
            .unwrap();
        let unrelated_steer = store
            .append_message_meta(
                &session,
                "user",
                "pending steer from unrelated run",
                Some(json!({"steer":{"run_id":"unrelated-run"}}).to_string()),
            )
            .unwrap();
        let mut cache = ContextCache::default();
        cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        let candidates = cache.included_steer_candidates().to_vec();
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.id.clone())
                .collect::<Vec<_>>(),
            vec![resumed_steer.id.clone(), unrelated_steer.id.clone()]
        );
        let eligible = steer_message_ids_for_run(&candidates, "resumed-run", Some("paused-run"));
        assert_eq!(eligible, vec![resumed_steer.id.clone()]);

        assert!(store
            .mark_steering_context_included(
                &session,
                "resumed-run",
                cache.last_included_seq(),
                &eligible,
                Some("paused-run"),
                1,
            )
            .unwrap());

        let messages = store.list_messages(&session).unwrap();
        let resumed_meta: Value = serde_json::from_str(
            messages
                .iter()
                .find(|message| message.id == resumed_steer.id)
                .unwrap()
                .meta
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        let unrelated_meta: Value = serde_json::from_str(
            messages
                .iter()
                .find(|message| message.id == unrelated_steer.id)
                .unwrap()
                .meta
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(resumed_meta["steer"]["run_id"], "resumed-run");
        assert_eq!(resumed_meta["steer"]["step"], 1);
        assert_eq!(resumed_meta["steer"]["context_included"], true);
        assert_eq!(unrelated_meta["steer"]["run_id"], "unrelated-run");
        assert_eq!(unrelated_meta["steer"]["context_included"], Value::Null);
    }

    #[test]
    fn editing_steered_message_clears_provenance_and_rebuilds_context_candidates() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        let message = store
            .append_message_meta(
                &session,
                "user",
                "original steered content",
                Some(
                    json!({
                        "review_context":{"path":"fixture.rs"},
                        "steer":{"run_id":"run","step":2,"context_included":true}
                    })
                    .to_string(),
                ),
            )
            .unwrap();
        let mut cache = ContextCache::default();
        cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        assert_eq!(cache.included_user_message_ids(), &[message.id.clone()]);
        assert!(cache.included_steer_message_ids().is_empty());

        let edited = store
            .edit_message(&session, &message.id, "replacement content")
            .unwrap()
            .unwrap();
        let meta: Value = serde_json::from_str(edited.meta.as_deref().unwrap()).unwrap();
        assert_eq!(meta["review_context"]["path"], "fixture.rs");
        assert!(meta.get("steer").is_none());

        cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        assert_eq!(cache.included_user_message_ids(), &[message.id]);
        assert!(cache.included_steer_message_ids().is_empty());
    }

    #[test]
    fn unrelated_unconfirmed_steers_are_not_stamp_candidates_for_this_run() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        let old_steer = store
            .append_message_meta(
                &session,
                "user",
                "unconfirmed steer from another run",
                Some(json!({"steer":{"run_id":"other-run"}}).to_string()),
            )
            .unwrap();
        let mut cache = ContextCache::default();
        cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        let eligible =
            steer_message_ids_for_run(cache.included_steer_candidates(), "current-run", None);
        assert!(eligible.is_empty());
        assert!(!store
            .mark_steering_context_included(
                &session,
                "current-run",
                cache.last_included_seq(),
                &eligible,
                None,
                1,
            )
            .unwrap());
        assert_eq!(
            steer_message_ids_for_run(
                cache.included_steer_candidates(),
                "current-run",
                Some("other-run"),
            ),
            vec![old_steer.id]
        );
    }

    #[test]
    fn shared_context_keeps_settled_content_between_steps() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        store
            .append_message_meta(&session, "user", "settled message", None)
            .unwrap();
        let mut cache = ContextCache::default();
        let (first, _, _) = cache
            .build_shared(&store, &session, "system", 1000, 0.9, None)
            .unwrap();
        let (same, _, _) = cache
            .build_shared(&store, &session, "system", 1000, 0.9, None)
            .unwrap();
        assert!(Arc::ptr_eq(&first, &same));
        let settled = first[1]["content"].as_str().unwrap().as_ptr();
        drop(first);
        drop(same);

        store
            .append_message_meta(&session, "assistant", "new answer", None)
            .unwrap();
        let (appended, _, _) = cache
            .build_shared(&store, &session, "system", 1000, 0.9, None)
            .unwrap();
        assert_eq!(appended[1]["content"].as_str().unwrap().as_ptr(), settled);
        assert_eq!(appended.len(), 3);

        // A live provider snapshot must stay immutable during a concurrent build.
        store
            .append_message_meta(&session, "user", "concurrent request", None)
            .unwrap();
        let (concurrent, _, _) = cache
            .build_shared(&store, &session, "system", 1000, 0.9, None)
            .unwrap();
        assert_eq!(appended.len(), 3);
        assert_eq!(concurrent.len(), 4);
    }

    #[test]
    fn compaction_slice_reads_only_the_uncheckpointed_range() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        store.conn.execute(
            "WITH RECURSIVE seqs(seq) AS (VALUES(1) UNION ALL SELECT seq+1 FROM seqs WHERE seq<20000)
             INSERT INTO messages(id,session_id,seq,role,content,created_at)
             SELECT printf('m%d',seq),?1,seq,'user',printf('message %d',seq),'fixture' FROM seqs",
            [&session],
        ).unwrap();
        for end in [5000, 10000, 19994] {
            store
                .save_checkpoint(&session, &format!("through {end}"), end)
                .unwrap();
        }
        let (summary, rows) = store.compaction_slice(&session, 19997).unwrap();
        assert_eq!(summary, "through 19994");
        assert_eq!(
            rows.iter().map(|m| m.seq).collect::<Vec<_>>(),
            [19995, 19996, 19997]
        );
        assert!(store
            .compaction_slice(&session, 19990)
            .unwrap()
            .1
            .is_empty());
    }

    #[test]
    fn context_cache_steer_ids_follow_turn_compaction() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        let messages: Vec<_> = (0..6)
            .map(|index| {
                store
                    .append_message_meta(
                        &session,
                        "user",
                        &format!("turn {index}"),
                        Some(json!({"steer":{"run_id":"run"}}).to_string()),
                    )
                    .unwrap()
            })
            .collect();
        let mut cache = ContextCache::default();
        let (before, needs_compaction, cut) = cache
            .build(&store, &session, "private prompt", 1, 0.8)
            .unwrap();
        assert!(needs_compaction);
        assert_eq!(cut, messages[2].seq);
        assert_eq!(
            before
                .iter()
                .filter(|message| message["role"] == "user")
                .count(),
            6
        );
        let expected_before: Vec<_> = messages.iter().map(|message| message.id.clone()).collect();
        assert_eq!(cache.included_user_message_ids(), expected_before);
        assert_eq!(cache.included_steer_message_ids(), expected_before);

        store
            .save_checkpoint(&session, "summary of the compacted turns", cut)
            .unwrap();
        let (after, _, _) = cache
            .build(&store, &session, "private prompt", 100_000, 0.8)
            .unwrap();
        let expected_after: Vec<_> = messages[3..]
            .iter()
            .map(|message| message.id.clone())
            .collect();
        assert_eq!(
            after
                .iter()
                .filter(|message| message["role"] == "user")
                .count(),
            expected_after.len()
        );
        assert_eq!(cache.included_user_message_ids(), expected_after);
        assert_eq!(cache.included_steer_message_ids(), expected_after);
        assert!(after[0]["content"]
            .as_str()
            .unwrap()
            .contains("summary of the compacted turns"));
    }
}

#[cfg(test)]
mod narrow_transcript_tests {
    use super::*;

    fn assert_projection_matches_full(store: &Store, session: &str) {
        let full = store.list_messages(session).unwrap();
        assert_eq!(
            store.last_message_seq(session).unwrap(),
            full.last().map_or(0, |row| row.seq)
        );
        let last_user = full.iter().rev().find(|row| row.role == "user");
        assert_eq!(
            store.last_user_message(session).unwrap(),
            last_user.map(|row| (row.id.clone(), row.seq, row.content.clone()))
        );
        let users: Vec<_> = full
            .iter()
            .filter(|row| row.role == "user" && !row.content.trim().is_empty())
            .map(|row| row.content.as_str())
            .collect();
        let legacy = users[users.len().saturating_sub(4)..]
            .join("\n")
            .chars()
            .take(2000)
            .collect::<String>();
        assert_eq!(store.recent_user_naming_input(session).unwrap(), legacy);
    }

    #[test]
    fn narrow_transcript_reads_keep_unicode_cap_and_empty_latest_user() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        let other = store.create_session(None).unwrap().id;
        store
            .append_message(&other, "user", "not this Session")
            .unwrap();
        assert_projection_matches_full(&store, &session);
        store
            .append_message(&session, "assistant", "no user yet")
            .unwrap();
        assert_projection_matches_full(&store, &session);

        let long_user = "ก中".repeat(1800);
        let long_tool = "unrelated tool output".repeat(120_000);
        for (role, content) in [
            ("user", "excluded oldest"),
            ("assistant", "assistant"),
            ("user", "oldest kept"),
            ("user", "\t\n"),
            ("user", long_user.as_str()),
            ("tool", long_tool.as_str()),
            ("user", "third kept"),
            ("user", "\u{2003}\u{00A0}"),
            ("user", "fourth kept"),
            ("user", ""),
            ("system-note", "last sequence is not the newest user"),
        ] {
            store.append_message(&session, role, content).unwrap();
        }
        assert_projection_matches_full(&store, &session);
        let recent = store.recent_user_naming_input(&session).unwrap();
        assert_eq!(recent.chars().count(), 2000);
        assert!(recent.starts_with("oldest kept\nก中"));
        assert!(store
            .last_user_message(&session)
            .unwrap()
            .unwrap()
            .2
            .is_empty());
    }

    #[test]
    fn narrow_transcript_reads_match_equal_sequences_in_both_directions() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        for (id, role, content) in [
            ("old", "user", "discarded"),
            ("z", "user", "first kept"),
            ("y", "user", "second kept"),
            ("x", "assistant", "ignored"),
            ("w", "user", "third kept"),
            ("v", "user", "last kept"),
            ("u", "user", "\u{2003}"),
        ] {
            store.conn.execute(
                "INSERT INTO messages(id,session_id,seq,role,content,created_at) VALUES(?1,?2,1,?3,?4,'fixture')",
                params![id, session, role, content],
            ).unwrap();
        }
        assert_projection_matches_full(&store, &session);
        assert_eq!(
            store.last_user_message(&session).unwrap(),
            Some(("u".into(), 1, "\u{2003}".into()))
        );
        assert_eq!(
            store.recent_user_naming_input(&session).unwrap(),
            "first kept\nsecond kept\nthird kept\nlast kept"
        );
    }
}

#[cfg(test)]
mod user_naming_text_tests {
    use super::*;
    use crate::namer::{naming_text, try_naming_text_from_contents};
    use std::cell::Cell;
    use unicode_segmentation::UnicodeSegmentation;

    const NAMING_TEXT_MAX_CHARS: usize = 1200;

    fn marked(token: &str) -> String {
        format!("{token}{}", "x".repeat(16_384))
    }

    fn long_multibyte() -> String {
        format!("{}ก{}", "a".repeat(799), "b".repeat(401))
    }

    fn huge_grapheme() -> String {
        format!("a{}", "\u{0301}".repeat(5_000))
    }

    fn user_contents(store: &Store, session_id: &str) -> Vec<String> {
        store
            .list_messages(session_id)
            .unwrap()
            .into_iter()
            .filter(|message| message.role == "user")
            .map(|message| message.content)
            .collect()
    }

    #[track_caller]
    fn assert_same(store: &Store, session_id: &str, label: &str) -> Option<String> {
        let got = store.user_naming_text(session_id).unwrap();
        if let Some(text) = &got {
            assert!(
                text.chars().count() <= NAMING_TEXT_MAX_CHARS,
                "{label} naming text is unbounded ({})",
                text.chars().count()
            );
        }
        assert_eq!(
            got,
            naming_text(&user_contents(store, session_id)),
            "{label}"
        );
        got
    }

    #[track_caller]
    fn assert_head_tail(got: &str, original: &str) {
        let got: Vec<char> = got.chars().collect();
        let original: Vec<char> = original.chars().collect();
        assert!(original.len() > 1200);
        assert_eq!(got.len(), NAMING_TEXT_MAX_CHARS);
        // The separator consumes three characters of the 1200-character budget.
        assert_eq!(&got[..797], &original[..797]);
        assert_eq!(&got[797..800], &['\n', '\u{2026}', '\n']);
        assert_eq!(&got[800..], &original[original.len() - 400..]);
    }

    #[test]
    fn user_naming_text_preserves_exact_unicode_head_and_tail() {
        let store = Store::open_in_memory().unwrap();
        let head = "日🦀e\u{0301}".repeat(200);
        let tail = "ก🦀\u{0301}日".repeat(100);
        let long = format!("{head}discarded middle{tail}");
        let id = transcript(&store, &[("user", &long)]);
        let got = assert_same(&store, &id, "Unicode head and tail").unwrap();
        assert_head_tail(&got, &long);
        assert!(got.starts_with('日'));
        assert!(got.ends_with(&tail));
    }

    fn transcript(store: &Store, rows: &[(&str, &str)]) -> String {
        let id = store.create_session(None).unwrap().id;
        for (role, content) in rows {
            store.append_message(&id, role, content).unwrap();
        }
        id
    }

    fn insert_user_at_seq(store: &Store, session_id: &str, seq: i64, content: &str) {
        store
            .conn
            .execute(
                "INSERT INTO messages(id,session_id,seq,role,content,created_at,meta) \
                 VALUES(?1,?2,?3,'user',?4,'2020-01-01T00:00:00Z',NULL)",
                rusqlite::params![uuid::Uuid::new_v4().to_string(), session_id, seq, content],
            )
            .unwrap();
    }

    #[test]
    fn user_naming_text_matches_naming_text_over_synthetic_rows() {
        let store = Store::open_in_memory().unwrap();
        let assistant = marked("ASSISTANT_ONLY");
        let tool = marked("TOOL_ONLY");
        let late = marked("LATE_ONLY");
        let cluster = huge_grapheme();
        let eleven = "e\u{0301}".repeat(11);
        assert_eq!(cluster.graphemes(true).count(), 1);
        assert!(cluster.chars().count() > 1200);
        assert_eq!(eleven.graphemes(true).count(), 11);
        assert!(eleven.chars().count() > 12);
        let substantive = "convert this csv to json\nkeep the header row";
        let mixed = transcript(
            &store,
            &[
                ("assistant", &assistant),
                ("tool", &tool),
                ("user", " \u{00A0}\u{3000}\u{2003}\t\r\n"),
                ("user", "  hi  "),
                ("user", &eleven),
                ("user", "\nab\n"),
                ("user", "\u{200B}"),
                ("user", &cluster),
                ("user", substantive),
                ("user", &late),
                ("assistant", &assistant),
            ],
        );
        let got = assert_same(&store, &mixed, "mixed").unwrap();
        // The first uncertain short request is now substantive, even when
        // it consists of eleven combining graphemes.
        assert_eq!(got, eleven);
        assert!(!got.contains("ASSISTANT_ONLY"));
        assert!(!got.contains("TOOL_ONLY"));
        assert!(!got.contains("LATE_ONLY"));
        assert!(got.contains('\u{0301}'));

        let later = "summarise the quarterly notes in one page";
        let earliest = "please convert this csv export into json";
        let ordered = store.create_session(None).unwrap().id;
        store.append_message(&ordered, "user", later).unwrap();
        store.append_message(&ordered, "user", &late).unwrap();
        store
            .append_message(&ordered, "assistant", &assistant)
            .unwrap();
        insert_user_at_seq(&store, &ordered, -1, " \u{00A0}\u{3000}\n");
        insert_user_at_seq(&store, &ordered, 0, earliest);
        let users = user_contents(&store, &ordered);
        assert!(users[0].trim().is_empty());
        assert_eq!(users[1], earliest);
        assert_eq!(
            assert_same(&store, &ordered, "seq order").as_deref(),
            Some(earliest)
        );

        let long = long_multibyte();
        assert_eq!(long.chars().count(), 1201);
        let long_id = transcript(
            &store,
            &[
                ("assistant", &assistant),
                ("user", "  hey  "),
                ("user", &long),
                ("tool", &tool),
                ("user", &late),
            ],
        );
        let got = assert_same(&store, &long_id, "long").unwrap();
        assert_head_tail(&got, &long);
        assert!(!got.contains("LATE_ONLY"));
        assert!(!got.contains("ASSISTANT_ONLY"));

        let exact = "b".repeat(1200);
        let exact_id = transcript(&store, &[("user", &exact), ("user", &late)]);
        let got = assert_same(&store, &exact_id, "exact 1200").unwrap();
        assert_eq!(got, exact);
        assert!(!got.contains('\u{2026}'));

        let thai11 = "ก".repeat(11);
        let thai12 = "ก".repeat(12);
        assert_eq!(thai11.graphemes(true).count(), 11);
        assert_eq!(thai12.graphemes(true).count(), 12);
        assert_eq!("hello there".graphemes(true).count(), 11);
        let graphemes = transcript(
            &store,
            &[
                ("user", " \u{00A0}\n"),
                ("user", &eleven),
                ("user", "hello there"),
                ("user", &thai11),
                ("user", &thai12),
                ("user", &late),
                ("assistant", &assistant),
            ],
        );
        let got = assert_same(&store, &graphemes, "short combining request").unwrap();
        assert_eq!(got, eleven);
        assert!(got.contains('\u{0301}'));
        assert!(!got.contains("LATE_ONLY"));

        let short_nl = transcript(
            &store,
            &[
                ("tool", &tool),
                ("user", "hi"),
                ("user", "go\non"),
                ("user", &late),
            ],
        );
        assert_eq!(
            assert_same(&store, &short_nl, "short newline").as_deref(),
            Some("go\non")
        );
    }

    #[test]
    fn user_naming_text_retains_uncertain_short_requests_before_later_logs() {
        let store = Store::open_in_memory().unwrap();
        let late = marked("LATE_ONLY");
        for request in ["yo", "ab", "Fix the CI", "修复登录错误", "กกก", "e\u{0301}"] {
            let id = transcript(
                &store,
                &[("user", "hi"), ("user", request), ("user", &late)],
            );
            assert_eq!(
                assert_same(&store, &id, "short request").as_deref(),
                Some(request)
            );
        }
    }

    #[test]
    fn user_naming_text_none_and_all_trivial_users() {
        let store = Store::open_in_memory().unwrap();
        let assistant = marked("ASSISTANT_ONLY");
        let tool = marked("TOOL_ONLY");
        let cluster = huge_grapheme();
        assert_eq!(cluster.graphemes(true).count(), 1);

        let absent = transcript(&store, &[("assistant", &assistant), ("tool", &tool)]);
        assert_eq!(assert_same(&store, &absent, "no users"), None);

        let blank = " \u{00A0}\u{3000}\u{2003}\t\r\n";
        assert!(blank.trim().is_empty());
        let whitespace = transcript(
            &store,
            &[("user", ""), ("user", blank), ("assistant", &assistant)],
        );
        assert_eq!(assert_same(&store, &whitespace, "whitespace users"), None);

        let trivial = transcript(
            &store,
            &[
                ("user", blank),
                ("user", "  hi  "),
                ("user", "ok"),
                ("user", "thank you"),
                ("user", "!!!"),
                ("user", "hello"),
                ("tool", &tool),
            ],
        );
        let got = assert_same(&store, &trivial, "all trivial").unwrap();
        assert_eq!(got, "hi");
        assert!(!got.contains('\u{0301}'));

        let trimmed = transcript(&store, &[("user", "\nab\n"), ("assistant", &assistant)]);
        assert_eq!(
            assert_same(&store, &trimmed, "trimmed newline").as_deref(),
            Some("ab")
        );

        let zwsp = transcript(&store, &[("user", "\u{200B}")]);
        assert_eq!(
            assert_same(&store, &zwsp, "zwsp").as_deref(),
            Some("\u{200B}")
        );

        let only_cluster = transcript(
            &store,
            &[
                ("assistant", &assistant),
                ("user", blank),
                ("user", &cluster),
                ("tool", &tool),
            ],
        );
        let got = assert_same(&store, &only_cluster, "huge single grapheme").unwrap();
        assert_head_tail(&got, &cluster);
    }

    #[test]
    fn user_naming_text_does_not_decode_discarded_rows_or_columns() {
        let store = Store::open_in_memory().unwrap();
        let text = "please summarise this synthetic document";
        let id = transcript(
            &store,
            &[("assistant", "ignored"), ("user", text), ("user", "later")],
        );
        // Synthetic invalid values are read probes, never real session data.
        // The old full-row decoder reads metadata and every later content.
        store
            .conn
            .execute(
                "UPDATE messages SET meta='not-json' WHERE session_id=?1 AND role='assistant'",
                [&id],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE messages SET content=x'ff' WHERE session_id=?1 AND content='later'",
                [&id],
            )
            .unwrap();
        assert_eq!(store.user_naming_text(&id).unwrap().as_deref(), Some(text));
        assert!(store.list_messages(&id).is_err());
    }

    /// `last_relevant` is the last index the selector may pull. `pulls` counts
    /// the terminating `None` only when the scan exhausts the iterator.
    #[track_caller]
    fn scanned(rows: &[String], last_relevant: usize, pulls: usize) -> Option<String> {
        let seen = Cell::new(0usize);
        let got = try_naming_text_from_contents(std::iter::from_fn(|| {
            let index = seen.get();
            if index > last_relevant {
                panic!("selector read user row {index}; last relevant index is {last_relevant}");
            }
            seen.set(index + 1);
            rows.get(index)
                .map(|row| Ok::<&str, &'static str>(row.as_str()))
        }))
        .expect("probe");
        assert_eq!(seen.get(), pulls, "pulled user rows");
        if let Some(text) = &got {
            assert!(text.chars().count() <= NAMING_TEXT_MAX_CHARS);
        }
        assert_eq!(got, naming_text(rows));
        got
    }

    #[test]
    fn user_naming_text_stops_before_irrelevant_late_rows() {
        assert_eq!(scanned(&[], 0, 1), None);

        let all_trivial = vec![
            " \u{00A0}\u{3000}\n".to_string(),
            "  hi  ".to_string(),
            "ok".to_string(),
            "!!!".to_string(),
        ];
        assert_eq!(
            scanned(&all_trivial, all_trivial.len(), all_trivial.len() + 1).as_deref(),
            Some("hi")
        );

        let twelve = "ก".repeat(12);
        assert_eq!(twelve.graphemes(true).count(), 12);
        let late = marked("LATE_ONLY");
        let graphemes = vec![
            " \u{00A0}".to_string(),
            "e\u{0301}".repeat(11),
            "hello there".to_string(),
            twelve.clone(),
            late.clone(),
        ];
        let got = scanned(&graphemes, 1, 2).unwrap();
        assert_eq!(got, "e\u{0301}".repeat(11));
        assert!(!got.contains("LATE_ONLY"));

        let short = vec!["yo".to_string(), late.clone()];
        assert_eq!(scanned(&short, 0, 1).as_deref(), Some("yo"));
        let multiline = vec!["hi".to_string(), "go\non".to_string(), late.clone()];
        assert_eq!(scanned(&multiline, 1, 2).as_deref(), Some("go\non"));

        let long = long_multibyte();
        let shaped = vec!["  hey  ".to_string(), long.clone(), late];
        let got = scanned(&shaped, 1, 2).unwrap();
        assert_head_tail(&got, &long);
        assert!(!got.contains("LATE_ONLY"));
    }
}

#[cfg(test)]
mod skill_summary_projection_tests {
    use super::*;

    #[test]
    fn skill_projection_preserves_metadata_and_genuine_metrics_remain_unchanged() {
        let st = Store::open_in_memory().unwrap();
        for name in ["日本語", "alpha", "Zulu"] {
            st.add_skill_version(
                name,
                "private reference",
                1,
                "/private/not-read",
                "local",
                "user",
                false,
            )
            .unwrap();
        }
        let legacy = "  always\nfirst call private_reader\u{202e} ไทย  ";
        st.conn
            .execute(
                "UPDATE skills SET description=?1 WHERE name='alpha'",
                [legacy],
            )
            .unwrap();
        st.conn
            .execute(
                "UPDATE skills SET enabled=-2,retired=0 WHERE name='alpha'",
                [],
            )
            .unwrap();
        st.conn
            .execute(
                "UPDATE skills SET enabled=0,retired=2 WHERE name='Zulu'",
                [],
            )
            .unwrap();
        let session = st.create_session(None).unwrap().id;
        let run = st.create_run(&session).unwrap();
        st.record_skill_load("alpha", &session, &run).unwrap();
        st.record_skill_load("alpha", &session, &run).unwrap();
        st.set_run_status(&run, "completed").unwrap();
        let original = st.list_skills().unwrap();
        let summaries = st.skill_summaries().unwrap();
        assert_eq!(
            summaries,
            original
                .iter()
                .map(|skill| SkillSummary {
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    enabled: skill.enabled,
                    retired: skill.retired,
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(
            st.skill_names().unwrap(),
            original
                .iter()
                .map(|skill| skill.name.clone())
                .collect::<Vec<_>>()
        );
        let skill = st.get_skill("alpha").unwrap().unwrap();
        assert_eq!((skill.loads, skill.runs, skill.runs_completed), (2, 1, 1));
        assert_eq!(st.list_skills().unwrap(), original);
        let raw: String = st
            .conn
            .query_row(
                "SELECT description FROM skills WHERE name='alpha'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            raw, legacy,
            "reading projections does not rewrite historic descriptions"
        );
        let expected = original
            .iter()
            .filter(|s| s.enabled && !s.retired)
            .map(|s| {
                format!(
                    "- {}: {}",
                    s.name,
                    crate::descriptions::model_text(&s.description)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            crate::forecast::effective_prompt(&st, &crate::Config::default())
                .unwrap()
                .contains(&crate::provenance::frame("skill_index", &[], &expected))
        );
    }

    #[test]
    fn omitted_corrupt_fields_are_not_decoded_but_required_fields_and_sql_failures_propagate() {
        let st = Store::open_in_memory().unwrap();
        st.add_skill_version(
            "fixture",
            "reference",
            1,
            "/private/not-read",
            "local",
            "user",
            false,
        )
        .unwrap();
        st.conn
            .execute("UPDATE skills SET has_scripts='malformed-unused'", [])
            .unwrap();
        assert!(st.list_skills().is_err());
        assert_eq!(st.skill_summaries().unwrap().len(), 1);
        assert_eq!(st.skill_names().unwrap(), ["fixture"]);
        st.conn
            .execute("UPDATE skills SET description=x'FF'", [])
            .unwrap();
        assert!(st.skill_summaries().is_err());
        assert_eq!(st.skill_names().unwrap(), ["fixture"]);
        st.conn
            .execute("UPDATE skills SET description='reference'", [])
            .unwrap();
        st.conn.execute("DROP TABLE skill_loads", []).unwrap();
        assert_eq!(
            st.skill_summaries().unwrap().len(),
            1,
            "projection does not depend on history aggregates"
        );
        assert_eq!(st.skill_names().unwrap(), ["fixture"]);
        st.conn
            .execute("ALTER TABLE skills RENAME TO unavailable_skills", [])
            .unwrap();
        assert!(st.skill_summaries().is_err());
        assert!(st.skill_names().is_err());
    }
}

#[cfg(test)]
mod recent_failure_order_tests {
    use super::*;

    #[test]
    fn recent_failures_break_timestamp_ties_by_recording_order() {
        let store = Store::open_in_memory().unwrap();
        let tool = store
            .create_tool_version(
                "failure_order",
                "fixture",
                "{}",
                "{}",
                "function run(i){return i}",
                &Capabilities::default(),
                64,
                "agent",
            )
            .unwrap()
            .0
            .id;
        let insert = |tag: &str, timestamp: &str, status: &str| {
            store.conn.execute(
                "INSERT INTO invocations(id,tool_id,version,status,tag,input,error,created_at) VALUES(?1,?2,1,?3,?1,?4,?5,?6)",
                params![tag,tool,status,r#"{"text":"ไทย 日本語"}"#,"ผิดพลาด\n詳細",timestamp],
            ).unwrap();
        };
        insert("first", "2026-01-02T00:00:00Z", "failure");
        insert("second", "2026-01-02T00:00:00Z", "failure");
        insert("third", "2026-01-02T00:00:00Z", "failure");
        assert_eq!(store.recent_failures(&tool, 1).unwrap()[0].1, "third");
        insert("older_recorded_later", "2026-01-01T00:00:00Z", "failure");
        insert("success", "2026-01-04T00:00:00Z", "success");
        insert("running", "2026-01-04T00:00:00Z", "running");
        insert("newest", "2026-01-03T00:00:00Z", "failure");
        let rows = store.recent_failures(&tool, 10).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.1.as_str()).collect::<Vec<_>>(),
            ["newest", "third", "second", "first", "older_recorded_later"]
        );
        assert_eq!(store.recent_failures(&tool, 3).unwrap(), rows[..3]);
        assert!(store.recent_failures(&tool, 0).unwrap().is_empty());
        assert!(store.recent_failures("other_tool", 10).unwrap().is_empty());
        for (version, _, input, error) in rows {
            assert_eq!(version, 1);
            assert_eq!(input, r#"{"text":"ไทย 日本語"}"#);
            assert_eq!(error, "ผิดพลาด\n詳細");
        }
    }
}

#[cfg(test)]
mod primary_task_rating_tests {
    use super::*;

    fn primary_outcome(store: &Store, run_id: &str) -> String {
        store
            .conn
            .query_row(
                "SELECT outcome FROM task_stats WHERE run_id=?1 AND task_hash=''",
                params![run_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn record_primary(store: &Store, session_id: &str, run_id: &str, id: &str) {
        store
            .record_primary_task_with_id(
                id,
                "worker",
                "model",
                session_id,
                run_id,
                1,
                1,
                1,
                "completed",
            )
            .unwrap();
    }

    #[test]
    fn retry_updates_the_replaced_run_and_primary_task_with_or_without_a_fork() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session(Some("Q".into())).unwrap().id;
        st.append_message(&sid, "user", "private prompt").unwrap();
        let mut kept = Vec::new();
        for (i, keep) in [true, true, false].into_iter().enumerate() {
            let run = st.create_run(&sid).unwrap();
            let answer = format!("answer {i}");
            st.append_message(&sid, "assistant", &answer).unwrap();
            st.set_run_status(&run, "completed").unwrap();
            record_primary(&st, &sid, &run, &format!("task-{i}"));
            let fork = st.prepare_retry(&sid, keep).unwrap();
            assert_eq!(fork.is_some(), keep);
            if let Some(fork) = fork {
                assert_eq!(fork.name, format!("Original {:.8} · Q", fork.id));
                assert_eq!(fork.forked_from.as_deref(), Some(sid.as_str()));
                assert_eq!(st.list_messages(&fork.id).unwrap()[1].content, answer);
                kept.push(fork);
            }
            assert_eq!(st.run_metric(&run).unwrap().unwrap().outcome, "edited");
            assert_eq!(primary_outcome(&st, &run), "edited");
            assert_eq!(st.list_messages(&sid).unwrap().len(), 1);
        }
        assert_eq!(st.list_sessions().unwrap().len(), 3);
        assert_ne!(kept[0].name, kept[1].name);
        // A retry of a preserved answer stays flat, even with no Run rows
        // in that fork. Pre-numbering legacy titles are normalized too.
        let nested = st.prepare_retry(&kept[0].id, true).unwrap().unwrap();
        assert_eq!(nested.name, format!("Original {:.8} · Q", nested.id));
        st.rename_session(&kept[1].id, "Q · original answer · original answer")
            .unwrap();
        let legacy = st.prepare_retry(&kept[1].id, true).unwrap().unwrap();
        assert_eq!(legacy.name, format!("Original {:.8} · Q", legacy.id));
    }

    #[test]
    fn retry_is_atomic_and_does_not_discredit_an_unrelated_answer() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session(None).unwrap().id;
        st.append_message(&sid, "user", "task").unwrap();
        let run = st.create_run(&sid).unwrap();
        st.append_message(&sid, "assistant", "answer").unwrap();
        st.set_run_status(&run, "completed").unwrap();
        record_primary(&st, &sid, &run, "primary");
        // Fail after the fork and feedback have both been written.
        st.conn
            .execute_batch(
                "CREATE TEMP TRIGGER stop_retry BEFORE DELETE ON messages
            BEGIN SELECT RAISE(ABORT, 'synthetic edit failure'); END;",
            )
            .unwrap();
        assert!(st
            .prepare_retry(&sid, true)
            .unwrap_err()
            .to_string()
            .contains("synthetic edit failure"));
        assert_eq!(st.list_sessions().unwrap().len(), 1);
        assert_eq!(st.list_messages(&sid).unwrap()[1].content, "answer");
        assert_eq!(st.run_metric(&run).unwrap().unwrap().outcome, "completed");
        assert_eq!(primary_outcome(&st, &run), "completed");
        st.conn.execute_batch("DROP TRIGGER stop_retry;").unwrap();

        // A later unattached turn is not part of this Run.
        st.append_message(&sid, "user", "another task").unwrap();
        st.append_message(&sid, "assistant", "separate reply")
            .unwrap();
        st.prepare_retry(&sid, false).unwrap();
        assert_eq!(st.run_metric(&run).unwrap().unwrap().outcome, "completed");
        assert_eq!(primary_outcome(&st, &run), "completed");
    }

    #[test]
    fn retry_refuses_a_trailing_steer_without_touching_history_or_feedback() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session(None).unwrap().id;
        st.append_message(&sid, "user", "task").unwrap();
        let run = st.create_run(&sid).unwrap();
        st.append_message(&sid, "assistant", "partial").unwrap();
        st.append_message_meta(
            &sid,
            "user",
            "just a fragment",
            Some(json!({"steer":{"run_id":run}}).to_string()),
        )
        .unwrap();
        st.append_message(&sid, "tool", "synthetic").unwrap();
        st.set_run_status(&run, "completed").unwrap();
        record_primary(&st, &sid, &run, "primary");
        for keep in [true, false] {
            let error = st.prepare_retry(&sid, keep).unwrap_err().to_string();
            assert!(error.contains("mid-Run steer"), "{error}");
            assert!(!error.contains("fragment"));
        }
        assert_eq!(st.list_sessions().unwrap().len(), 1);
        assert_eq!(st.list_messages(&sid).unwrap().len(), 4);
        assert_eq!(st.run_metric(&run).unwrap().unwrap().outcome, "completed");
        assert_eq!(primary_outcome(&st, &run), "completed");
    }

    #[test]
    fn run_feedback_and_child_respawns_are_isolated_even_for_the_same_role() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session(None).unwrap().id;
        let other = st.create_run(&sid).unwrap();
        st.set_run_status(&other, "completed").unwrap();
        record_primary(&st, &sid, &other, "unrelated");
        let run = st.create_run(&sid).unwrap();
        st.set_run_status(&run, "completed").unwrap();
        let child_hash = "91e4b953ab1cd201";
        st.record_task_with_id(
            "child",
            "worker",
            "model",
            &sid,
            &run,
            child_hash,
            1,
            1,
            1,
            "completed",
        )
        .unwrap();
        record_primary(&st, &sid, &run, "primary");
        let child_outcome = || {
            st.conn
                .query_row(
                    "SELECT outcome FROM task_stats WHERE id='child'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap()
        };

        st.mark_task_respawned("worker", &run, "").unwrap();
        assert_eq!(primary_outcome(&st, &run), "completed");
        st.rate_run(&sid, None, "bad", None).unwrap();
        assert_eq!(primary_outcome(&st, &run), "rated_bad");
        assert_eq!(child_outcome(), "completed");
        st.mark_last_run_followup(&sid, "edited").unwrap();
        st.mark_last_run_followup(&sid, "corrected").unwrap();
        st.rate_run(&sid, Some(&run), "", None).unwrap();
        assert_eq!(primary_outcome(&st, &run), "edited", "first follow-up wins");
        assert_eq!(child_outcome(), "completed");

        st.mark_task_respawned("worker", &run, child_hash).unwrap();
        assert_eq!(child_outcome(), "respawned");
        assert_eq!(primary_outcome(&st, &run), "edited");
        st.rate_run(&sid, None, "good", None).unwrap();
        assert_eq!(primary_outcome(&st, &run), "edited");
        assert_eq!(child_outcome(), "respawned");
        assert_eq!(primary_outcome(&st, &other), "completed");
    }

    #[test]
    fn clearing_or_replacing_legacy_bad_rating_repairs_only_its_completed_children() {
        for replacement in ["", "good"] {
            let st = Store::open_in_memory().unwrap();
            let sid = st.create_session(None).unwrap().id;
            let other_sid = st.create_session(None).unwrap().id;
            let run = st.create_run(&sid).unwrap();
            st.set_run_status(&run, "completed").unwrap();
            let other = st.create_run(&sid).unwrap();
            st.set_run_status(&other, "completed").unwrap();
            record_primary(&st, &sid, &run, "primary");

            // Shape left by the old Run-wide downvote, followed by a correction.
            st.ex(
                "UPDATE runs SET rating='bad', followup='corrected' WHERE id=?1",
                [&run],
            )
            .unwrap();
            st.ex(
                "UPDATE task_stats SET outcome='rated_bad' WHERE id='primary'",
                [],
            )
            .unwrap();
            let child = |id: &str, session: &str, parent: &str, outcome: &str| {
                st.record_task_with_id(
                    id,
                    "worker",
                    "model",
                    session,
                    parent,
                    "child-hash",
                    1,
                    1,
                    1,
                    outcome,
                )
                .unwrap();
            };
            child("legacy", &sid, &run, "rated_bad");
            child("other-run", &sid, &other, "rated_bad");
            child("other-session", &other_sid, &run, "rated_bad");
            let unchanged = [
                "completed",
                "respawned",
                "failed",
                "limit",
                "edited",
                "corrected",
            ];
            for outcome in unchanged {
                child(outcome, &sid, &run, outcome);
            }
            let outcome = |id: &str| {
                st.conn
                    .query_row("SELECT outcome FROM task_stats WHERE id=?1", [id], |row| {
                        row.get::<_, String>(0)
                    })
                    .unwrap()
            };
            st.rate_run(&sid, Some(&run), "bad", None).unwrap();
            assert_eq!(outcome("legacy"), "rated_bad");
            st.rate_run(&sid, Some(&run), replacement, None).unwrap();
            assert_eq!(outcome("legacy"), "completed");
            assert_eq!(outcome("primary"), "corrected");
            assert_eq!(outcome("other-session"), "rated_bad");
            for expected in unchanged {
                assert_eq!(outcome(expected), expected);
            }

            // An unrelated legacy row without a bad Run verdict is not rewritten.
            assert_eq!(outcome("other-run"), "rated_bad");
            st.rate_run(&sid, Some(&other), replacement, None).unwrap();
            assert_eq!(outcome("other-run"), "rated_bad");
            st.rate_run(&sid, Some(&run), "bad", None).unwrap();
            assert_eq!(outcome("primary"), "rated_bad");
            assert_eq!(
                outcome("legacy"),
                "completed",
                "new downvotes exclude children"
            );
        }
    }

    #[test]
    fn primary_task_update_failure_rolls_back_run_feedback_and_allows_retry() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session(None).unwrap().id;
        let run = st.create_run(&sid).unwrap();
        st.set_run_status(&run, "completed").unwrap();
        record_primary(&st, &sid, &run, "primary");
        st.conn
            .execute_batch(
                "CREATE TEMP TRIGGER reject_feedback BEFORE UPDATE ON task_stats
             BEGIN SELECT RAISE(ABORT,'fixture update failure'); END;",
            )
            .unwrap();
        assert!(st.rate_run(&sid, None, "bad", Some("fixture")).is_err());
        st.transaction(|nested| {
            assert!(nested.mark_last_run_followup(&sid, "edited").is_err());
            Ok(())
        })
        .unwrap();
        let unchanged: bool = st
            .conn
            .query_row(
                "SELECT rating='' AND rating_comment IS NULL AND followup='' FROM runs WHERE id=?1",
                params![run],
                |row| row.get(0),
            )
            .unwrap();
        assert!(unchanged);
        assert_eq!(primary_outcome(&st, &run), "completed");
        st.conn
            .execute_batch("DROP TRIGGER reject_feedback")
            .unwrap();
        st.mark_last_run_followup(&sid, "corrected").unwrap();
        assert_eq!(primary_outcome(&st, &run), "corrected");
    }

    #[test]
    fn late_primary_task_insertion_and_unrating_preserve_corrections() {
        for correction_first in [true, false] {
            let store = Store::open_in_memory().unwrap();
            let session_id = store.create_session(None).unwrap().id;
            let run_id = store.create_run(&session_id).unwrap();
            store.set_run_status(&run_id, "completed").unwrap();
            if correction_first {
                store
                    .mark_last_run_followup(&session_id, "corrected")
                    .unwrap();
            }
            store
                .rate_run(&session_id, Some(&run_id), "bad", None)
                .unwrap();
            if !correction_first {
                store.mark_last_run_followup(&session_id, "edited").unwrap();
            }
            record_primary(&store, &session_id, &run_id, "task");
            assert_eq!(primary_outcome(&store, &run_id), "rated_bad");

            store
                .rate_run(&session_id, Some(&run_id), "", None)
                .unwrap();
            assert_eq!(
                primary_outcome(&store, &run_id),
                if correction_first {
                    "corrected"
                } else {
                    "edited"
                }
            );
        }

        let store = Store::open_in_memory().unwrap();
        let session_id = store.create_session(None).unwrap().id;
        let run_id = store.create_run(&session_id).unwrap();
        store.set_run_status(&run_id, "completed").unwrap();
        store
            .rate_run(&session_id, Some(&run_id), "bad", None)
            .unwrap();
        record_primary(&store, &session_id, &run_id, "task");
        store
            .mark_last_run_followup(&session_id, "corrected")
            .unwrap();
        assert_eq!(primary_outcome(&store, &run_id), "rated_bad");
        store
            .rate_run(&session_id, Some(&run_id), "", None)
            .unwrap();
        assert_eq!(primary_outcome(&store, &run_id), "corrected");
    }

    #[test]
    fn inserted_primary_task_preserves_both_feedback_orders_for_each_correction() {
        for followup in ["edited", "corrected"] {
            for correction_first in [true, false] {
                let store = Store::open_in_memory().unwrap();
                let session_id = store.create_session(None).unwrap().id;
                let run_id = store.create_run(&session_id).unwrap();
                store.set_run_status(&run_id, "completed").unwrap();
                record_primary(&store, &session_id, &run_id, "task");

                if correction_first {
                    store.mark_last_run_followup(&session_id, followup).unwrap();
                    assert_eq!(primary_outcome(&store, &run_id), followup);
                    store
                        .rate_run(&session_id, Some(&run_id), "bad", None)
                        .unwrap();
                } else {
                    store
                        .rate_run(&session_id, Some(&run_id), "bad", None)
                        .unwrap();
                    store.mark_last_run_followup(&session_id, followup).unwrap();
                }

                let run_outcome = store.run_metric(&run_id).unwrap().unwrap().outcome;
                assert_eq!(run_outcome, "rated_bad");
                assert_eq!(primary_outcome(&store, &run_id), run_outcome);

                store
                    .rate_run(&session_id, Some(&run_id), "", None)
                    .unwrap();
                assert_eq!(
                    store.run_metric(&run_id).unwrap().unwrap().outcome,
                    followup
                );
                assert_eq!(primary_outcome(&store, &run_id), followup);
            }
        }
    }

    #[test]
    fn clearing_rating_before_primary_task_insertion_restores_unrated_outcome() {
        for (followup, expected) in [
            ("", "completed"),
            ("edited", "edited"),
            ("corrected", "corrected"),
        ] {
            let store = Store::open_in_memory().unwrap();
            let session_id = store.create_session(None).unwrap().id;
            let run_id = store.create_run(&session_id).unwrap();
            store.set_run_status(&run_id, "completed").unwrap();
            if !followup.is_empty() {
                store.mark_last_run_followup(&session_id, followup).unwrap();
            }
            store
                .rate_run(&session_id, Some(&run_id), "bad", None)
                .unwrap();
            store
                .rate_run(&session_id, Some(&run_id), "", None)
                .unwrap();
            record_primary(&store, &session_id, &run_id, "task");

            assert_eq!(primary_outcome(&store, &run_id), expected);
        }
    }
}

#[cfg(test)]
#[path = "fork_projection_tests.rs"]
mod fork_projection_tests;

#[cfg(test)]
#[path = "thinking_metadata_tests.rs"]
mod thinking_metadata_tests;

#[cfg(test)]
#[path = "applied_proposal_read_tests.rs"]
mod applied_proposal_read_tests;
#[cfg(test)]
#[path = "proposal_memory_tests.rs"]
mod proposal_memory_tests;

#[cfg(test)]
#[path = "pending_attachment_inventory_storage_tests.rs"]
mod pending_attachment_inventory_tests;

#[path = "reviewed_reference_store.rs"]
mod reviewed_reference_store;

#[cfg(test)]
#[path = "preview_schema_compat_tests.rs"]
mod preview_schema_compat_tests;

#[path = "session_selection_store.rs"]
mod session_selection_store;

#[cfg(test)]
mod transcript_page_tests {
    use super::*;

    #[test]
    fn v87_history_upgrade_keeps_messages_schedules_tool_quota_and_spend() {
        check_history_upgrade(87);
    }

    #[test]
    fn v88_history_upgrade_preserves_run_memory_cascades_and_backup() {
        check_history_upgrade(88);
    }

    fn check_history_upgrade(source: i64) {
        let dir =
            std::env::temp_dir().join(format!("fl-v{source}-history-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("history.db");
        let before = schema_at(source).unwrap();
        before.pragma_update(None, "user_version", source).unwrap();
        before
            .execute_batch(
                "INSERT INTO sessions(id,name,created_at,updated_at)
                    VALUES('s','Existing session','2026-12-01','2026-12-01');
                 INSERT INTO messages(id,session_id,seq,role,content,created_at)
                    VALUES('m1','s',1,'user','Existing request','2026-12-01'),
                          ('m2','s',2,'assistant','Existing reply','2026-12-01');
                 INSERT INTO jobs(id,prompt,session_id,cron,schedule_text,next_run,enabled,approved,author,created_at,overlap)
                    VALUES('j','Existing job','s','0 9 * * 1-5','weekdays at 9 am',
                           '2031-01-06T09:00:00Z',1,1,'user','2026-12-01','queue');
                 INSERT INTO tool_kv(namespace,key,value,updated_at)
                    VALUES('shared:fixture','key','{\"note\":\"λ\"}','2026-12-01'),
                          ('harness:fixture','meta','true','2026-12-01');
                 INSERT INTO runs(id,session_id,status,created_at,updated_at,run_usd_parent_id)
                    VALUES('prior','s','resumed','2026-12-01','2026-12-01',NULL),
                          ('continued','s','interrupted','2026-12-01','2026-12-01','prior');
                 INSERT INTO memories(id,text,dedup_key,enabled,created_at,updated_at)
                    VALUES('mem-a','one','one',1,'',''),('mem-b','two','two',0,'','');
                 INSERT INTO run_memories(run_id,memory_id)
                    VALUES('prior','mem-a'),('continued','mem-b');
                 INSERT INTO run_usage(session_id,run_id,model,prompt_tokens,completion_tokens,reasoning_tokens,cached_tokens,cost,created_at)
                    VALUES('s','prior','fixture-model',20,10,0,0,0.50,'2026-12-01'),
                          ('s','continued','fixture-model',8,4,0,0,0.25,'2026-12-01');",
            )
            .unwrap();
        before
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();

        let store = Store::open(&path).unwrap();
        let assert_schema = |conn: &Connection, version: i64, has_revision: bool| {
            assert_eq!(
                conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                    .unwrap(),
                version
            );
            assert_eq!(
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name='transcript_mutation_revision')",
                    [],
                    |row| row.get::<_, bool>(0)
                )
                .unwrap(),
                has_revision
            );
            assert_eq!(
                conn.pragma_query_value(None, "integrity_check", |row| row.get::<_, String>(0))
                    .unwrap(),
                "ok"
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
                0
            );
        };
        assert_schema(&store.conn, SCHEMA_VERSION, true);
        let backup = newest_backup(&path).expect("required pre-upgrade backup");
        let backup =
            Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        assert_schema(&backup, source, false);

        // Compare the persisted values and relationships, not just row counts.
        for sql in [
            "SELECT json_array(id,name,created_at,updated_at) FROM sessions WHERE id='s'",
            "SELECT json_group_array(json_array(id,session_id,seq,role,content,created_at))
             FROM (SELECT * FROM messages WHERE session_id='s' ORDER BY seq)",
            "SELECT json_array(id,session_id,prompt,cron,schedule_text,next_run,enabled,approved,author,created_at,overlap)
             FROM jobs WHERE id='j'",
            "SELECT json_group_array(json_array(namespace,key,value,updated_at))
             FROM (SELECT * FROM tool_kv ORDER BY namespace,key)",
            "SELECT json_array(singleton,bytes) FROM tool_store_profile_usage",
            "SELECT json_group_array(json_array(run_id,memory_id))
             FROM (SELECT * FROM run_memories ORDER BY run_id,memory_id)",
            "SELECT json_group_array(json_array(id,session_id,status,run_usd_parent_id))
             FROM (SELECT * FROM runs ORDER BY id)",
            "SELECT json_group_array(json_array(session_id,run_id,model,prompt_tokens,completion_tokens,cost))
             FROM (SELECT * FROM run_usage ORDER BY run_id)",
        ] {
            let read = |conn: &Connection| {
                conn.query_row(sql, [], |row| row.get::<_, String>(0))
                    .unwrap()
            };
            assert_eq!(read(&store.conn), read(&before), "live: {sql}");
            assert_eq!(read(&backup), read(&before), "backup: {sql}");
        }

        assert_eq!(store.run_usd_ancestor_ids("continued").unwrap(), ["prior"]);
        let usage = store.run_usd_usage_rows("continued").unwrap();
        assert_eq!(usage.len(), 2);
        assert_eq!(usage.iter().map(|row| row.6.unwrap()).sum::<f64>(), 0.75);

        let payload = json!({"note": "λ"});
        let used = ("shared:fixture".len() + "key".len() + payload.to_string().len()) as u64;
        let profile_bytes = || {
            store
                .conn
                .query_row("SELECT bytes FROM tool_store_profile_usage", [], |row| {
                    row.get::<_, u64>(0)
                })
                .unwrap()
        };
        assert_eq!(profile_bytes(), used);
        let refused = store
            .kv_set_with_profile_limit("shared:fixture", "key", &json!({"note": "λλ"}), used)
            .unwrap_err();
        assert!(refused.to_string().contains("profile Tool store is full"));
        assert_eq!(
            store.kv_get("shared:fixture", "key").unwrap(),
            Some(payload)
        );
        assert_eq!(profile_bytes(), used);
        store
            .kv_set_with_profile_limit("shared:fixture", "key", &json!("λ"), used)
            .unwrap();
        assert_eq!(
            profile_bytes(),
            ("shared:fixture".len() + "key".len() + "\"λ\"".len()) as u64
        );
        assert!(store.kv_delete("shared:fixture", "key").unwrap());
        assert_eq!(profile_bytes(), 0);
        assert_eq!(
            store.kv_get("harness:fixture", "meta").unwrap(),
            Some(json!(true))
        );

        assert_eq!(store.transcript_mutation_revision("s").unwrap(), 0);
        store.append_message("s", "assistant", "New reply").unwrap();
        assert_eq!(store.transcript_mutation_revision("s").unwrap(), 0);
        assert!(store
            .edit_message("s", "m1", "Edited request")
            .unwrap()
            .is_some());
        assert!(store.transcript_mutation_revision("s").unwrap() > 0);
        let revision = store.transcript_mutation_revision("s").unwrap();
        let deleted = store
            .conn
            .execute("DELETE FROM messages WHERE id='m1'", [])
            .unwrap();
        assert_eq!(deleted, 1);
        assert!(store.transcript_mutation_revision("s").unwrap() > revision);

        // Exercise both v88 cascades on the upgraded copy, never the backup.
        let links = |conn: &Connection| {
            conn.query_row("SELECT COUNT(*) FROM run_memories", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(links(&store.conn), 2);
        assert!(store.delete_memory("mem-a").unwrap());
        assert_eq!(links(&store.conn), 1);
        store
            .conn
            .execute("DELETE FROM runs WHERE id='continued'", [])
            .unwrap();
        assert_eq!(links(&store.conn), 0);
        assert_eq!(links(&backup), 2);

        drop(backup);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tail_and_older_pages_are_bounded_and_ordered() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session(Some("synthetic transcript fixture".into()))
            .unwrap();
        for index in 1..=5 {
            store
                .append_message(&session.id, "assistant", &format!("message {index}"))
                .unwrap();
        }

        let (tail, has_older) = store.list_messages_tail_page(&session.id, 2).unwrap();
        assert_eq!(
            tail.iter().map(|message| message.seq).collect::<Vec<_>>(),
            [4, 5]
        );
        assert!(has_older);

        let (older, has_older) = store
            .list_messages_before_page(&session.id, tail[0].seq, 2)
            .unwrap();
        assert_eq!(
            older.iter().map(|message| message.seq).collect::<Vec<_>>(),
            [2, 3]
        );
        assert!(has_older);

        let (oldest, has_older) = store
            .list_messages_before_page(&session.id, older[0].seq, 2)
            .unwrap();
        assert_eq!(
            oldest.iter().map(|message| message.seq).collect::<Vec<_>>(),
            [1]
        );
        assert!(!has_older);
        assert_eq!(
            store
                .list_messages_after(&session.id, tail[0].seq)
                .unwrap()
                .iter()
                .map(|message| message.seq)
                .collect::<Vec<_>>(),
            [5]
        );
    }

    #[test]
    fn five_thousand_message_cursor_distinguishes_appends_from_history_mutations() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session(Some("synthetic reconnect fixture".into()))
            .unwrap();
        let mut edited_id = None;
        for index in 1..=5000 {
            let message = store
                .append_message(
                    &session.id,
                    if index % 2 == 0 { "user" } else { "assistant" },
                    &format!("message {index}"),
                )
                .unwrap();
            if index == 2500 {
                edited_id = Some(message.id);
            }
        }

        let initial_revision = store.transcript_mutation_revision(&session.id).unwrap();
        let (tail, has_older) = store.list_messages_tail_page(&session.id, 100).unwrap();
        assert_eq!(tail.len(), 100);
        assert_eq!(tail.first().unwrap().seq, 4901);
        assert_eq!(tail.last().unwrap().seq, 5000);
        assert!(has_older);
        assert!(store
            .list_messages_after(&session.id, 5000)
            .unwrap()
            .is_empty());

        let appended = store
            .append_message(&session.id, "assistant", "message 5001")
            .unwrap();
        assert_eq!(
            store.transcript_mutation_revision(&session.id).unwrap(),
            initial_revision
        );
        assert_eq!(
            store
                .list_messages_after(&session.id, 5000)
                .unwrap()
                .iter()
                .map(|message| message.seq)
                .collect::<Vec<_>>(),
            [5001]
        );

        store
            .conn
            .execute(
                "UPDATE messages SET meta=?1 WHERE id=?2",
                params![r#"{"tag":"metadata-only"}"#, appended.id],
            )
            .unwrap();
        let metadata_revision = store.transcript_mutation_revision(&session.id).unwrap();
        assert!(metadata_revision > initial_revision);

        store
            .edit_message(&session.id, edited_id.as_deref().unwrap(), "rewritten 2500")
            .unwrap();
        let changed_revision = store.transcript_mutation_revision(&session.id).unwrap();
        assert!(changed_revision > metadata_revision);
        let (reset_tail, has_older) = store.list_messages_tail_page(&session.id, 100).unwrap();
        assert_eq!(reset_tail.last().unwrap().seq, 2500);
        assert!(has_older);
    }
}

#[cfg(test)]
#[path = "storage_full_tests.rs"]
mod storage_full_tests;

#[cfg(test)]
#[test]
fn run_memory_reads_are_indexed_and_only_decode_linked_notes() -> Result<()> {
    let store = Store::open_in_memory()?;
    let session = store.create_session(None)?.id;
    let run = store.create_run(&session)?;
    let other = store.create_run(&session)?;
    // Insertion order breaks ties, not the memory id or link order.
    store.conn.execute_batch(
        "INSERT INTO memories(id,text,dedup_key,enabled,created_at,updated_at) VALUES
         ('z','first','first',0,'2',''), ('a','second','second',1,'2',''),
         ('b','earlier','earlier',1,'1','');
         WITH RECURSIVE fixture(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM fixture WHERE n<2000)
         INSERT INTO memories(id,text,dedup_key,created_at,updated_at)
         SELECT 'other-'||n, 'fixture', 'other-'||n, '', '' FROM fixture;",
    )?;
    store.conn.execute(
        "INSERT INTO run_memories SELECT ?1,id FROM memories WHERE id LIKE 'other-%'",
        [&other],
    )?;
    store.set_run_memories(&run, &["a".into(), "b".into(), "z".into()])?;
    // A malformed note in a different Run must not break this report.
    store
        .conn
        .execute("UPDATE memories SET text=x'80' WHERE id='other-1'", [])?;
    assert!(store.list_memories().is_err());
    let rows = store.run_memories(&run)?;
    assert_eq!(
        rows.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["b", "z", "a"]
    );
    assert!(!rows[1].enabled);
    assert_eq!(store.run_memory_count(&run)?, 3);
    assert!(store.run_memories("absent")?.is_empty());
    assert_eq!(store.run_memory_count("absent")?, 0);
    // Count links without fetching text; detail decoding still surfaces errors.
    assert_eq!(store.run_memory_count(&other)?, 2000);
    assert!(store.run_memories(&other).is_err());
    assert!(store.delete_memory("b")?);
    assert_eq!(store.run_memory_count(&run)?, 2);
    assert_eq!(store.run_memories(&run)?.len(), 2);

    for sql in [RUN_MEMORIES_SQL, RUN_MEMORY_COUNT_SQL] {
        let plan = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
            .query_map([&run], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(
            plan.contains("(run_id=?)") && !plan.contains("SCAN "),
            "{plan}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod run_memory_migration_tests {
    use super::*;

    fn legacy() -> Result<Connection> {
        let conn = schema_at(87)?;
        conn.execute_batch(
            "PRAGMA user_version=87;
             PRAGMA foreign_keys=ON;
             INSERT INTO sessions(id,name,created_at,updated_at)
               VALUES('s','active','',''),('t','other','','');
             INSERT INTO runs(id,session_id,status,steps,run_usd_parent_id,created_at,updated_at) VALUES
               ('a','s','paused',7,NULL,'',''),('b','s','completed',2,'a','',''),
               ('c','t','completed',1,NULL,'','');
             INSERT INTO run_usage(session_id,run_id,model,prompt_tokens,completion_tokens,reasoning_tokens,cached_tokens,cost,created_at)
               VALUES('s','a','test',1,2,0,0,0.25,'');
             INSERT INTO memories(id,text,dedup_key,enabled,created_at,updated_at)
               VALUES('m','one','one',1,'',''),('n','two','two',0,'','');
             INSERT INTO run_memories VALUES
               ('a','m'),('b','n'),('c','n'),('a','gone'),('missing','n'),('missing','gone');
             INSERT INTO jobs(id,prompt,session_id,created_at) VALUES('j','test','t','');
             INSERT INTO job_runs(id,job_id,session_id,trigger,status,started_at)
               VALUES('h','j','t','manual','done','');",
        )?;
        Ok(conn)
    }

    fn links(conn: &Connection) -> Result<Vec<String>> {
        let mut stmt =
            conn.prepare("SELECT run_id || ':' || memory_id FROM run_memories ORDER BY 1")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn scalar(conn: &Connection, sql: &str) -> Result<i64> {
        Ok(conn.query_row(sql, [], |row| row.get(0))?)
    }

    #[test]
    fn v87_run_memory_upgrade_preserves_backup_lineage_and_live_links() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("fl-v87-links-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("legacy.db");
        let conn = legacy()?;
        conn.execute("UPDATE sessions SET deleted_at=?1 WHERE id='s'", [now()])?;
        let original = links(&conn)?;
        conn.execute("VACUUM INTO ?1", [path.to_string_lossy().as_ref()])?;
        drop(conn);

        let store = Store::open(&path)?;
        let backup = newest_backup(&path).expect("mandatory pre-migration backup");
        let report = crate::backup_verification::inspect(&backup)?;
        assert_eq!(report.schema_version, 87);
        assert_eq!(report.tables["run_memories"], 6);
        let before =
            Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(links(&before)?, original);
        assert_eq!(
            scalar(
                &before,
                "SELECT COUNT(*) FROM sessions WHERE id='s' AND deleted_at IS NOT NULL"
            )?,
            1
        );
        drop(before);

        assert_eq!(scalar(&store.conn, "PRAGMA user_version")?, SCHEMA_VERSION);
        assert_eq!(links(&store.conn)?, ["a:m", "b:n", "c:n"]);
        assert!(store.session_deleted("s")?);
        assert_eq!(store.run_memories("a")?[0].id, "m");
        assert!(!store.run_memories("b")?[0].enabled);
        assert_eq!(store.run_usd_ancestor_ids("b")?, ["a"]);
        assert_eq!(store.run_usd_usage_rows("b")?[0].6, Some(0.25));
        assert_eq!(store.run_steps("a")?, 7);
        assert_eq!(
            store.get_job("j")?.unwrap().session_id.as_deref(),
            Some("t")
        );
        assert_eq!(store.job_runs("j", 1)?[0].session_id.as_deref(), Some("t"));
        assert_eq!(scalar(&store.conn, "SELECT count(*) FROM pragma_foreign_key_list('run_memories') WHERE on_delete='CASCADE'")?, 2);
        assert_eq!(scalar(&store.conn, "SELECT count(*) FROM pragma_index_info('idx_run_memories_memory') WHERE seqno=0 AND name='memory_id'")?, 1);
        drop(store);

        let store = Store::open(&path)?;
        assert_eq!(newest_backup(&path).as_ref(), Some(&backup));
        // A stale capture must not prevent a later valid link in the same batch.
        store.set_run_memories("missing", &["m".into()])?;
        store.set_run_memories("a", &["gone".into(), "m".into(), "n".into()])?;
        assert_eq!(links(&store.conn)?, ["a:m", "a:n", "b:n", "c:n"]);
        assert!(store.session_deleted("s")?);
        store.set_run_memories("c", &["m".into()])?;
        assert_eq!(links(&store.conn)?, ["a:m", "a:n", "b:n", "c:m", "c:n"]);
        assert!(store.delete_memory("m")?);
        assert!(store.get_memory("m")?.is_none());
        store.set_run_memories("a", &["m".into()])?;
        assert_eq!(
            store
                .run_memories("a")?
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["n"]
        );
        assert_eq!(
            store
                .run_memories("c")?
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["n"]
        );
        assert_eq!(links(&store.conn)?, ["a:n", "b:n", "c:n"]);
        assert!(store.restore_session("s")?.is_some());
        assert!(!store.session_deleted("s")?);
        assert_eq!(links(&store.conn)?, ["a:n", "b:n", "c:n"]);
        assert!(store.get_memory("m")?.is_none());
        assert!(store.soft_delete_session("s")?);
        assert_eq!(links(&store.conn)?, ["a:n", "b:n", "c:n"]);
        assert!(store.restore_session("s")?.is_some());
        assert!(store.delete_session("s")?);
        assert_eq!(links(&store.conn)?, ["c:n"]);
        assert_eq!(
            scalar(&store.conn, "SELECT count(*) FROM pragma_foreign_key_check")?,
            0
        );
        drop(store);
        assert_eq!(
            crate::backup_verification::inspect(&backup)?.sha256,
            report.sha256
        );
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn failed_run_memory_rebuild_rolls_back_original_table_and_version() -> Result<()> {
        let conn = legacy()?;
        let original = links(&conn)?;
        // A collision on the final CREATE INDEX forces failure after the rename.
        conn.execute_batch("CREATE INDEX idx_run_memories_memory ON runs(session_id);")?;
        let error = migrate(&conn, None, &mut |_, _| {}).unwrap_err();
        assert!(format!("{error:#}").contains("idx_run_memories_memory"));
        assert_eq!(scalar(&conn, "PRAGMA user_version")?, 87);
        assert_eq!(
            scalar(
                &conn,
                "SELECT count(*) FROM pragma_foreign_key_list('run_memories')"
            )?,
            0
        );
        assert_eq!(links(&conn)?, original);
        conn.execute_batch("DROP INDEX idx_run_memories_memory;")?;
        migrate(&conn, None, &mut |_, _| {})?;
        assert_eq!(links(&conn)?, ["a:m", "b:n", "c:n"]);
        assert_eq!(scalar(&conn, "PRAGMA user_version")?, SCHEMA_VERSION);
        Ok(())
    }
}

#[cfg(test)]
mod job_schedule_migration_tests {
    use super::*;

    #[test]
    fn schedule_text_migration_backfills_existing_cron() {
        let conn = schema_at(85).unwrap();
        conn.execute(
            "INSERT INTO jobs(id,prompt,cron,next_run,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![
                "legacy-job",
                "synthetic prompt",
                "0 9 * * 1-5",
                "2026-12-07T09:00:00Z",
                "2026-12-01T00:00:00Z"
            ],
        )
        .unwrap();
        let (_, migration) = MIGRATIONS
            .iter()
            .find(|(version, _)| *version == 86)
            .unwrap();
        migration(&conn).unwrap();
        let schedule_text: String = conn
            .query_row(
                "SELECT schedule_text FROM jobs WHERE id='legacy-job'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(schedule_text, "0 9 * * 1-5");
    }

    #[test]
    fn v85_schedule_backfill_rolls_back_and_can_be_retried() {
        let conn = schema_at(85).unwrap();
        conn.execute_batch(
            "PRAGMA user_version=85;
             INSERT INTO jobs(id,prompt,cron,next_run,created_at)
               VALUES('j','legacy','0 9 * * 1-5','2031-01-01T09:00:00Z','2026-12-01T00:00:00Z');
             CREATE TEMP TRIGGER stop_backfill BEFORE UPDATE ON jobs
               BEGIN SELECT RAISE(ABORT, 'synthetic backfill failure'); END;",
        )
        .unwrap();
        let err = migrate(&conn, None, &mut |_, _| {}).unwrap_err();
        assert!(format!("{err:#}").contains("synthetic backfill failure"));
        let version = || {
            conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(version(), 85);
        let columns: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('jobs') WHERE name='schedule_text'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(columns, 0);
        conn.execute_batch("DROP TRIGGER stop_backfill;").unwrap();
        migrate(&conn, None, &mut |_, _| {}).unwrap();
        assert_eq!(version(), SCHEMA_VERSION);
        let source: String = conn
            .query_row("SELECT schedule_text FROM jobs WHERE id='j'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(source, "0 9 * * 1-5");
    }

    #[test]
    fn v84_upgrade_preserves_sessions_messages_jobs_and_options() {
        let dir = std::env::temp_dir().join(format!("fl-v84-upgrade-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v84.db");
        {
            let conn = Connection::open(&path).unwrap();
            for (target, step) in MIGRATIONS {
                if target <= 84 {
                    step(&conn).unwrap();
                }
            }
            conn.execute_batch("PRAGMA user_version=84;").unwrap();
            conn.execute(
                "INSERT INTO sessions(id,name,model,reasoning_effort,created_at,updated_at) VALUES('s1','kept session','synthetic-model','high','2026-12-01T00:00:00Z','2026-12-01T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages(id,session_id,seq,role,content,created_at) VALUES('m1','s1',1,'user','kept message','2026-12-01T00:00:01Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs(id,prompt,session_id,cron,next_run,enabled,approved,author,created_at,overlap,deliver) VALUES('j1','kept job','s1','0 9 * * 1-5','2026-12-07T09:00:00Z',1,1,'user','2026-12-01T00:00:00Z','queue','{\"notify\":true}')",
                [],
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let backup = newest_backup(&path).expect("pre-migration backup was retained");
        let backup_conn =
            Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let backup_version: i64 = backup_conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(backup_version, 84);
        let integrity: String = backup_conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let backup_data: (String, String, String) = backup_conn
            .query_row(
                "SELECT sessions.name, messages.content, jobs.cron
                 FROM sessions
                 JOIN messages ON messages.session_id = sessions.id
                 JOIN jobs ON jobs.session_id = sessions.id
                 WHERE sessions.id = 's1' AND messages.id = 'm1' AND jobs.id = 'j1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            backup_data,
            (
                "kept session".into(),
                "kept message".into(),
                "0 9 * * 1-5".into()
            )
        );
        drop(backup_conn);

        let session: (String, Option<String>, Option<String>) = store
            .conn
            .query_row(
                "SELECT name,model,reasoning_effort FROM sessions WHERE id='s1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            session,
            (
                "kept session".into(),
                Some("synthetic-model".into()),
                Some("high".into())
            )
        );

        let message: (String, i64, String) = store
            .conn
            .query_row(
                "SELECT session_id,seq,content FROM messages WHERE id='m1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(message, ("s1".into(), 1, "kept message".into()));

        let job: (String, String, String, String, String, Option<String>) = store
            .conn
            .query_row(
                "SELECT prompt,cron,schedule_text,next_run,overlap,deliver FROM jobs WHERE id='j1'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            job,
            (
                "kept job".into(),
                "0 9 * * 1-5".into(),
                "0 9 * * 1-5".into(),
                "2026-12-07T09:00:00Z".into(),
                "queue".into(),
                Some("{\"notify\":true}".into())
            )
        );

        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
