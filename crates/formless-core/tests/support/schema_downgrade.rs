use rusqlite::{Connection, Result};

const CURRENT_SCHEMA_VERSION: i64 = 85;

pub fn recreate_at_version(conn: &Connection, version: i64) -> Result<()> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    assert_eq!(current, CURRENT_SCHEMA_VERSION);
    assert!((1..CURRENT_SCHEMA_VERSION).contains(&version));

    if version < 85 {
        conn.execute_batch(
            "DROP TABLE IF EXISTS model_blame_signals;
             DROP TABLE IF EXISTS optimizer_model_holds;
             DROP TABLE IF EXISTS session_model_changes;
             DROP TABLE IF EXISTS session_model_state;",
        )?;
        for (table, column) in [
            ("sessions", "model_provider"),
            ("invocations", "model_provider"),
            ("invocations", "model_role"),
            ("invocations", "model_requested"),
            ("invocations", "model_used"),
            ("invocations", "model_change_id"),
        ] {
            drop_column(conn, table, column)?;
        }
    }
    if version < 84 {
        drop_column(conn, "subagents", "served_model")?;
    }
    if version < 83 {
        drop_column(conn, "invocations", "served_models")?;
    }
    if version < 82 {
        drop_column(conn, "jobs", "source_session_id")?;
    }
    if version < 81 {
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_imported_session_bundles_session;
             DROP TABLE IF EXISTS imported_session_bundles;",
        )?;
    }
    if version < 80 {
        conn.execute_batch("DROP TABLE IF EXISTS messages_unicode_fts;")?;
    }
    if version < 79 {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS tool_invocation_summary_insert;
             DROP TRIGGER IF EXISTS tool_invocation_summary_update;
             DROP TRIGGER IF EXISTS tool_invocation_summary_delete;
             DROP TRIGGER IF EXISTS tool_invocation_sessions_insert;
             DROP TRIGGER IF EXISTS tool_invocation_sessions_delete;
             DROP INDEX IF EXISTS idx_inv_tool_created;
             DROP TABLE IF EXISTS tool_invocation_sessions;
             DROP TABLE IF EXISTS tool_invocation_summary;",
        )?;
    }
    if version < 78 {
        drop_column(conn, "queued_messages", "no_pending_attachments")?;
    }
    if version < 77 {
        conn.execute_batch("DROP TABLE IF EXISTS durable_send_receipts;")?;
    }
    if version >= 71 && version < 76 {
        drop_column(conn, "topics", "limits")?;
    }
    if version >= 71 && version < 75 {
        drop_column(conn, "topics", "permission_rules")?;
    }
    if version < 74 {
        drop_column(conn, "messages", "generated_by")?;
    }
    if version >= 71 && version < 73 {
        drop_column(conn, "topics", "allow_external_context")?;
    }
    if version < 71 {
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_sessions_parent;
             DROP INDEX IF EXISTS idx_topics_status_updated;
             DROP INDEX IF EXISTS idx_topics_parent;
             DROP INDEX IF EXISTS idx_topic_features_status;
             DROP INDEX IF EXISTS idx_topic_attempts_feature;
             DROP TABLE IF EXISTS topic_attempts;
             DROP TABLE IF EXISTS topic_features;
             DROP TABLE IF EXISTS topic_source_messages;
             DROP TABLE IF EXISTS topic_repo_locks;
             DROP TABLE IF EXISTS topics;
             DROP TABLE IF EXISTS profile_metadata;",
        )?;
        for column in [
            "topic_attempt_id",
            "topic_id",
            "harness_kind",
            "session_kind",
            "parent_session_id",
        ] {
            drop_column(conn, "sessions", column)?;
        }
    }
    if version < 70 {
        conn.execute_batch("DROP INDEX IF EXISTS idx_queued_order;")?;
        drop_column(conn, "queued_messages", "position")?;
        drop_column(conn, "queued_messages", "revision")?;
    }

    conn.execute_batch(&format!("PRAGMA user_version={version};"))
}

fn drop_column(conn: &Connection, table: &str, column: &str) -> Result<()> {
    conn.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN {column}"))
}
