//! Storage performance work (schema v39): the indexes the query plans
//! asked for, and the Session summary (`message_count`, `preview`,
//! `last_run_status`) denormalised onto the Session row and kept true by
//! triggers, so the Sessions list is one scan instead of three correlated
//! subqueries per Session.

use formless_core::storage::SCHEMA_VERSION;
use formless_core::Store;
use rusqlite::{params, Connection};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::PathBuf;
use std::time::{Duration, Instant};

thread_local! {
    static SEARCH_ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}

struct SearchAllocator;

fn record_search_allocation(bytes: usize) {
    let _ = SEARCH_ALLOCATED.try_with(|allocated| {
        if let Some(total) = allocated.get() {
            allocated.set(Some(total.saturating_add(bytes)));
        }
    });
}

// SAFETY: all allocations and releases use System. The counters use only
// constant-initialized thread-local Cells and saturating integer arithmetic.
unsafe impl GlobalAlloc for SearchAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_search_allocation(layout.size());
        // SAFETY: the caller supplies a valid nonzero layout, forwarded unchanged.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_search_allocation(layout.size());
        // SAFETY: the caller supplies a valid nonzero layout and System zeroes the result.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record_search_allocation(size);
        // SAFETY: ptr belongs to System with this layout and the caller supplies the new size.
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr and layout are the original allocation pair from System.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static SEARCH_ALLOCATOR: SearchAllocator = SearchAllocator;

fn large_hit_search(messages: usize, large_hits: usize, budget: Duration) {
    let db = temp_db("large-search");
    let store = Store::open(&db).unwrap();
    let session = store.create_session(None).unwrap();
    let conn = Connection::open(&db).unwrap();
    if messages > large_hits {
        conn.execute(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<?2)
             INSERT INTO messages(id, session_id, seq, role, content, created_at)
             SELECT 'large-search-fixture-'||n, ?1, n, 'assistant', 'ordinary transcript', '2026' FROM seq",
            params![session.id, messages - large_hits],
        ).unwrap();
    }
    let marker = " before needle here ";
    let body = format!("{}{marker}", "x".repeat((1024 * 1024) - marker.len()));
    let tx = conn.unchecked_transaction().unwrap();
    for i in 0..large_hits {
        tx.execute(
            "INSERT INTO messages(id, session_id, seq, role, content, created_at)
             VALUES (?1, ?2, ?3, 'assistant', ?4, '2026')",
            params![
                format!("large-hit-{i}"),
                session.id,
                messages - large_hits + i + 1,
                body
            ],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(body);
    drop(conn);

    let started = Instant::now();
    SEARCH_ALLOCATED.with(|allocated| allocated.set(Some(0)));
    let result = store.search_sessions("needle", large_hits);
    let allocated = SEARCH_ALLOCATED.with(|allocated| allocated.replace(None).unwrap());
    let elapsed = started.elapsed();
    let hits = result.unwrap();
    assert_eq!(hits.len(), large_hits);
    assert!(hits.iter().all(|hit| hit.snippet.contains(marker)));
    assert!(hits.iter().all(|hit| hit.snippet.chars().count() <= 102));
    // Gross Rust heap allocation is an upper bound on peak live allocations
    // caused by the query. The budget scales with result count, not body length.
    assert!(
        allocated < (64 * 1024) + large_hits * 4096,
        "{allocated} bytes"
    );
    assert!(
        elapsed < budget,
        "search took {elapsed:?}, budget {budget:?}"
    );
    println!("{messages} messages, {large_hits} MiB-sized hits: {elapsed:?}, {allocated} Rust heap bytes");
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn search_allocation_does_not_scale_with_megabyte_hits() {
    large_hit_search(3, 3, Duration::from_secs(10));
}

#[test]
#[ignore = "run in release mode: builds a one-million-message database"]
fn million_message_search_fits_its_allocation_and_latency_budget() {
    large_hit_search(1_000_000, 100, Duration::from_secs(30));
}

fn temp_db(tag: &str) -> PathBuf {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let db = std::env::temp_dir()
        .join(format!("fl-perf-{tag}-{short}"))
        .join("f.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    db
}

fn index_names(db: &PathBuf) -> Vec<String> {
    let c = Connection::open(db).unwrap();
    let mut stmt = c
        .prepare("SELECT name FROM sqlite_master WHERE type='index' ORDER BY name")
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn v39_ships_the_missing_indexes() {
    let db = temp_db("idx");
    let store = Store::open(&db).unwrap();
    assert!(SCHEMA_VERSION >= 39);
    store.create_session(Some("s".into())).unwrap();
    let names = index_names(&db);
    for want in [
        "idx_runs_session",
        "idx_inv_run",
        "idx_inv_session",
        "idx_inv_running",
        "idx_artifacts_session",
        "idx_audit_created",
        "idx_checkpoints_session",
        "idx_run_usage_created",
    ] {
        assert!(names.iter().any(|n| n == want), "missing index {want}");
    }
}

#[test]
fn session_list_pages_bound_10k_fixture_and_use_the_order_index() {
    let db = temp_db("session-list-page");
    let store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "WITH RECURSIVE seq(n) AS (
             SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 10000
         )
         INSERT INTO sessions(id, name, created_at, updated_at)
         SELECT 'session-' || n, 'fixture', '2026-01-01', '2026-01-01' FROM seq;
         UPDATE sessions SET deleted_at='2026-01-02'
         WHERE id LIKE 'session-%' AND CAST(substr(id, 9) AS INTEGER) <= 25;
         UPDATE sessions SET archived=1
         WHERE id LIKE 'session-%' AND CAST(substr(id, 9) AS INTEGER) BETWEEN 26 AND 50;",
    )
    .unwrap();

    let started = Instant::now();
    let first = store
        .list_sessions_page(Some(200), None, None, None)
        .unwrap();
    let bytes = serde_json::to_vec(&first).unwrap().len();
    let elapsed = started.elapsed();
    assert_eq!(first.total, 9_975);
    assert_eq!(first.sessions.len(), 200);
    assert!(first.next_cursor.is_some());
    assert!(bytes < 1_000_000, "page serialized to {bytes} bytes");
    assert!(elapsed < Duration::from_millis(50), "page took {elapsed:?}");

    let second = store
        .list_sessions_page(Some(200), first.next_cursor.as_deref(), None, None)
        .unwrap();
    assert_eq!(second.sessions.len(), 200);
    assert_ne!(
        first.sessions.last().unwrap().id,
        second.sessions.first().unwrap().id
    );

    let unarchived = store
        .list_sessions_page(None, None, Some("FIXTURE"), Some(false))
        .unwrap();
    assert_eq!(unarchived.total, 9_950);
    assert_eq!(unarchived.sessions.len(), 200);
    let archived = store
        .list_sessions_page(None, None, None, Some(true))
        .unwrap();
    assert_eq!(archived.total, 25);
    let no_match = store
        .list_sessions_page(None, None, Some("not present"), None)
        .unwrap();
    assert_eq!(no_match.total, 0);
    assert!(no_match.sessions.is_empty());

    let mut plan = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT s.* FROM sessions s WHERE s.deleted_at IS NULL
             ORDER BY s.archived, s.pinned DESC, s.updated_at DESC, s.id LIMIT 201",
        )
        .unwrap();
    let details = plan
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let details = details.join("\n");
    assert!(details.contains("idx_sessions_catalog_order"), "{details}");
    assert!(!details.contains("USE TEMP B-TREE"), "{details}");
    println!("10k sessions: first page {elapsed:?}, {bytes} bytes; plan: {details}");

    drop(plan);
    assert_eq!(store.list_sessions().unwrap().len(), first.total as usize);
    drop(conn);
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn session_pages_order_equal_keys_by_id_and_reject_bad_cursors() {
    let db = temp_db("session-page-ties");
    let store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "INSERT INTO sessions(id, name, created_at, updated_at) VALUES
         ('tie-e', 'e', 'same', 'same'),
         ('tie-c', 'c', 'same', 'same'),
         ('tie-a', 'a', 'same', 'same'),
         ('tie-d', 'd', 'same', 'same'),
         ('tie-b', 'b', 'same', 'same');",
    )
    .unwrap();
    drop(conn);

    let mut cursor = None;
    let mut ids = Vec::new();
    loop {
        let page = store
            .list_sessions_page(Some(1), cursor.as_deref(), None, None)
            .unwrap();
        assert_eq!(page.total, 5);
        ids.extend(page.sessions.into_iter().map(|session| session.id));
        let Some(next) = page.next_cursor else {
            break;
        };
        cursor = Some(next);
    }
    assert_eq!(ids, ["tie-a", "tie-b", "tie-c", "tie-d", "tie-e"]);
    assert!(store
        .list_sessions_page(Some(1), Some("sessions:v1:not-base64"), None, None)
        .is_err());

    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn truncated_catalog_reports_the_same_resume_target_as_the_unfiltered_list() {
    let db = temp_db("session-resume");
    let store = Store::open(&db).unwrap();
    let raw = Connection::open(&db).unwrap();
    raw.execute_batch(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<200)
         INSERT INTO sessions(id, name, pinned, created_at, updated_at)
         SELECT printf('pin-%03d', n), 'fixture', 1, '0', '1' FROM seq;
         INSERT INTO sessions(id, name, pinned, archived, deleted_at, created_at, updated_at) VALUES
         ('recent-a','fixture',0,0,NULL,'0','2'),
         ('recent-z','fixture',0,0,NULL,'0','2'),
         ('archived','fixture',1,1,NULL,'0','3'),
         ('trashed','fixture',1,0,'4','0','4');",
    )
    .unwrap();
    let check = |expected: &str| {
        let page = store.list_sessions_page(None, None, None, None).unwrap();
        assert_eq!(page.sessions.len(), 200);
        assert!(page.sessions.iter().all(|s| s.pinned && !s.archived));
        assert_eq!(page.resume_id.as_deref(), Some(expected));
        let list = store.list_sessions().unwrap();
        assert_eq!(
            list.iter()
                .filter(|s| !s.archived)
                .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
                .unwrap()
                .id,
            expected
        );
        let next = store
            .list_sessions_page(None, page.next_cursor.as_deref(), None, None)
            .unwrap();
        assert!(next.resume_id.is_none());
        assert!(next.next_cursor.is_none());
    };
    check("recent-z");
    raw.execute_batch("UPDATE sessions SET updated_at='2' WHERE id LIKE 'pin-%'")
        .unwrap();
    check("recent-z");
    raw.execute_batch("UPDATE sessions SET updated_at='5' WHERE id LIKE 'pin-%'")
        .unwrap();
    check("pin-200");
    for (query, archived) in [(Some("fixture"), None), (None, Some(false))] {
        let page = store
            .list_sessions_page(Some(1), None, query, archived)
            .unwrap();
        assert!(page.next_cursor.is_some());
        assert!(page.resume_id.is_none());
    }
    raw.execute_batch("UPDATE sessions SET archived=1").unwrap();
    let archived_only = store.list_sessions_page(Some(1), None, None, None).unwrap();
    assert!(archived_only.next_cursor.is_some());
    assert!(archived_only.resume_id.is_none());
    drop(raw);
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn catalog_index_is_derived_only_on_writable_opens() {
    let db = temp_db("session-catalog-index");
    let store = Store::open(&db).unwrap();
    let first = store.create_session(Some("first".into())).unwrap().id;
    let second = store.create_session(Some("second".into())).unwrap().id;
    drop(store);

    let check_schema = |expected_indexes: i64| {
        let raw =
            Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let version: i64 = raw
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let indexes: i64 = raw.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_sessions_catalog_order'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(indexes, expected_indexes);
        let usage_tables: i64 = raw.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tool_store_profile_usage'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(usage_tables, 1);
    };
    check_schema(1);
    // Simulate a current profile created before this derived index existed.
    Connection::open(&db)
        .unwrap()
        .execute_batch("DROP INDEX idx_sessions_catalog_order;")
        .unwrap();
    check_schema(0);
    let reader = Store::open_reader(&db).unwrap();
    let page = reader.list_sessions_page(None, None, None, None).unwrap();
    assert_eq!(page.total, 2);
    assert!(page
        .sessions
        .iter()
        .any(|s| s.id == first && s.name == "first"));
    assert!(page
        .sessions
        .iter()
        .any(|s| s.id == second && s.name == "second"));
    let truncated = reader
        .list_sessions_page(Some(1), None, None, None)
        .unwrap();
    assert!(truncated.next_cursor.is_some());
    assert_eq!(
        truncated.resume_id.as_deref(),
        page.sessions
            .iter()
            .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
            .map(|s| s.id.as_str())
    );
    drop(reader);
    check_schema(0);
    for _ in 0..2 {
        let reopened = Store::open(&db).unwrap();
        assert_eq!(
            reopened.list_sessions_page(None, None, None, None).unwrap(),
            page
        );
        drop(reopened);
        check_schema(1);
    }
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn opening_a_v67_database_adds_query_indexes_once_without_changing_checkpoint_rows() {
    let db = temp_db("checkpoint-usage-indexes");
    let store = Store::open(&db).unwrap();
    let session = store.create_session(Some("fixture".into())).unwrap().id;
    store.save_checkpoint(&session, "first", 5).unwrap();
    store
        .save_checkpoint(&session, "later row at the same sequence", 5)
        .unwrap();
    drop(store);

    let raw = Connection::open(&db).unwrap();
    raw.execute_batch(
        "DROP INDEX idx_checkpoints_session;
         DROP INDEX idx_run_usage_created;
         DROP TABLE messages_unicode_fts;
         PRAGMA user_version=67;",
    )
    .unwrap();
    let before: String = raw.query_row(
        "SELECT summary FROM checkpoints WHERE session_id=?1 ORDER BY up_to_seq DESC, rowid DESC LIMIT 1",
        [&session],
        |row| row.get(0),
    ).unwrap();
    drop(raw);
    assert!(!index_names(&db)
        .iter()
        .any(|n| n == "idx_checkpoints_session"));

    let store = Store::open(&db).unwrap();
    assert_eq!(
        store.latest_checkpoint(&session).unwrap(),
        Some((before, 5))
    );
    assert_eq!(store.list_checkpoints(&session).unwrap().len(), 2);
    let migrated_indexes = index_names(&db);
    assert!(migrated_indexes
        .iter()
        .any(|n| n == "idx_checkpoints_session"));
    assert!(migrated_indexes
        .iter()
        .any(|n| n == "idx_run_usage_created"));
    let raw = Connection::open(&db).unwrap();
    let schema: i64 = raw
        .pragma_query_value(None, "schema_version", |row| row.get(0))
        .unwrap();
    assert_eq!(
        raw.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        SCHEMA_VERSION
    );
    drop(store);
    drop(Store::open(&db).unwrap());
    assert_eq!(
        raw.pragma_query_value(None, "schema_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        schema
    );
    assert_eq!(migrated_indexes, index_names(&db));
    drop(raw);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn session_summary_is_maintained_by_triggers() {
    let db = temp_db("summary");
    let store = Store::open(&db).unwrap();
    let sid = store.create_session(Some("summary".into())).unwrap().id;

    // Nothing yet.
    let s = store.get_session(&sid).unwrap().unwrap();
    assert_eq!(s.message_count, 0);
    assert_eq!(s.preview, None);

    // Appends count, the preview follows the newest user message.
    let m1 = store
        .append_message(&sid, "user", "first question")
        .unwrap();
    store
        .append_message(&sid, "assistant", "an answer")
        .unwrap();
    let s = store.get_session(&sid).unwrap().unwrap();
    assert_eq!(s.message_count, 2, "assistant message counted too");
    assert_eq!(s.preview.as_deref(), Some("first question"));
    store
        .append_message(&sid, "user", "second question")
        .unwrap();
    let s = store.get_session(&sid).unwrap().unwrap();
    assert_eq!(s.message_count, 3);
    assert_eq!(s.preview.as_deref(), Some("second question"));

    // An edit rewrites the preview in place.
    store
        .edit_message(&sid, &m1.id, "edited first question")
        .unwrap();
    let s = store.get_session(&sid).unwrap().unwrap();
    assert_eq!(s.message_count, 1, "everything after the edit is gone");
    assert_eq!(s.preview.as_deref(), Some("edited first question"));

    // Deleting a middle message decrements without touching the preview;
    // deleting the newest user message recomputes it. (Deletes go through
    // a second connection: the Store only deletes messages as part of an
    // edit or a Session delete.)
    let a = store.append_message(&sid, "user", "keep me").unwrap();
    let b = store.append_message(&sid, "user", "drop me").unwrap();
    let raw = Connection::open(&db).unwrap();
    raw.execute("DELETE FROM messages WHERE id=?1", [&b.id])
        .unwrap();
    let s = store.get_session(&sid).unwrap().unwrap();
    assert_eq!(s.message_count, 2);
    assert_eq!(s.preview.as_deref(), Some("keep me"), "preview recomputed");
    raw.execute("DELETE FROM messages WHERE id=?1", [&a.id])
        .unwrap();
    let s = store.get_session(&sid).unwrap().unwrap();
    assert_eq!(s.message_count, 1);
    assert_eq!(s.preview.as_deref(), Some("edited first question"));

    // Runs drive last_run_status, and the newest Run wins even when an
    // older one changes afterwards.
    let r1 = store.create_run(&sid).unwrap();
    assert_eq!(
        store.get_session(&sid).unwrap().unwrap().last_run_status,
        Some("running".to_string())
    );
    store.set_run_status(&r1, "completed").unwrap();
    assert_eq!(
        store.get_session(&sid).unwrap().unwrap().last_run_status,
        Some("completed".to_string())
    );
    let r2 = store.create_run(&sid).unwrap();
    store.set_run_status(&r1, "interrupted").unwrap();
    assert_eq!(
        store.get_session(&sid).unwrap().unwrap().last_run_status,
        Some("running".to_string()),
        "the newest Run is still the one listed"
    );
    store.set_run_status(&r2, "completed").unwrap();

    // The list agrees with the row.
    let listed = store
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|x| x.id == sid)
        .unwrap();
    assert_eq!(listed.message_count, 1);
    assert_eq!(listed.preview.as_deref(), Some("edited first question"));
    assert_eq!(listed.last_run_status.as_deref(), Some("completed"));
}

/// Migration against a real, pre-v39 database: every Session's summary must
/// equal what the old correlated subqueries computed. Set `FORMLESS_BENCH_DB`
/// to a copy (never the live file: the migration writes).
#[test]
#[ignore = "needs FORMLESS_BENCH_DB pointing at a copy of a real database"]
fn migrates_a_real_database() {
    let path = std::env::var("FORMLESS_BENCH_DB")
        .expect("set FORMLESS_BENCH_DB to a copy of a historical database");
    let path = PathBuf::from(path);
    let started = std::time::Instant::now();
    let store = Store::open(&path).unwrap();
    println!("opened+migrated in {:?}", started.elapsed());

    // The truth, computed the pre-v39 way, through a second connection.
    let c = Connection::open(&path).unwrap();
    let old: Vec<(String, i64, Option<String>, Option<String>)> = {
        let mut stmt = c
            .prepare(
                "SELECT s.id,
                        (SELECT COUNT(*) FROM messages m WHERE m.session_id=s.id),
                        (SELECT content FROM messages m WHERE m.session_id=s.id AND m.role='user'
                           ORDER BY m.seq DESC LIMIT 1),
                        (SELECT status FROM runs r WHERE r.session_id=s.id
                           ORDER BY r.created_at DESC, r.rowid DESC LIMIT 1)
                 FROM sessions s",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let listed = store.list_sessions().unwrap();
    for (id, count, preview, status) in old {
        let Some(row) = listed.iter().find(|s| s.id == id) else {
            continue; // soft-deleted, not listed
        };
        assert_eq!(row.message_count, count, "message_count for {id}");
        let want = preview
            .as_deref()
            .map(|p| {
                p.lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            })
            .map(|p| {
                if p.chars().count() > 80 {
                    p.chars().take(80).collect::<String>() + "…"
                } else {
                    p
                }
            });
        assert_eq!(row.preview, want, "preview for {id}");
        assert_eq!(row.last_run_status, status, "last_run_status for {id}");
    }

    // Same process, same connection settings: the v39 list against the
    // pre-v39 query it replaced.
    let new_sql = "SELECT s.* FROM sessions s WHERE deleted_at IS NULL \
                   ORDER BY archived, pinned DESC, updated_at DESC";
    let old_sql = "SELECT s.*,
        (SELECT COUNT(*) FROM messages m WHERE m.session_id=s.id) AS message_count,
        (SELECT content FROM messages m WHERE m.session_id=s.id AND m.role='user' ORDER BY m.seq DESC LIMIT 1) AS preview,
        (SELECT status FROM runs r WHERE r.session_id=s.id ORDER BY r.created_at DESC, r.rowid DESC LIMIT 1) AS last_run_status
        FROM sessions s WHERE deleted_at IS NULL ORDER BY archived, pinned DESC, updated_at DESC";
    let time = |sql: &str| {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "PRAGMA busy_timeout=5000; PRAGMA cache_size=-32000; PRAGMA mmap_size=268435456;",
        )
        .unwrap();
        let run = || {
            let mut stmt = c.prepare_cached(sql).unwrap();
            stmt.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .count()
        };
        let _ = run();
        let t = std::time::Instant::now();
        for _ in 0..500 {
            std::hint::black_box(run());
        }
        t.elapsed() / 500
    };
    println!("list_sessions, v39 query: {:?}/op", time(new_sql));
    println!("list_sessions, v38 query: {:?}/op", time(old_sql));
    let t = std::time::Instant::now();
    for _ in 0..500 {
        std::hint::black_box(store.list_sessions().unwrap());
    }
    println!("Store::list_sessions:    {:?}/op", t.elapsed() / 500);
}

/// Per-operation latency of the paths the agent loop and the TUI hit.
/// `cargo test -p formless-core --release --test storage_perf -- --ignored
/// --nocapture` (release, or the numbers mean nothing).
#[test]
#[ignore = "benchmark: run with --release --ignored --nocapture"]
fn write_and_read_latency() {
    let db = temp_db("latency");
    let store = Store::open(&db).unwrap();
    let sid = store.create_session(Some("bench".into())).unwrap().id;
    let run = store.create_run(&sid).unwrap();
    let (tool, version) = store
        .create_tool_version(
            "bench_tool",
            "d",
            "{}",
            "{}",
            "function run(i){return i}",
            &Default::default(),
            256,
            "test",
        )
        .unwrap();

    fn time(label: &str, iters: usize, f: impl Fn()) {
        f();
        let t = std::time::Instant::now();
        for _ in 0..iters {
            f();
        }
        let per_op = t.elapsed() / iters as u32;
        println!("{label:44} {per_op:?}/op");
        // A deliberately generous smoke ceiling, not a machine-specific benchmark.
        assert!(
            per_op < std::time::Duration::from_millis(100),
            "{label}: {per_op:?}/op exceeds 100 ms"
        );
    }

    time("append_message", 400, || {
        std::hint::black_box(
            store
                .append_message(&sid, "user", "a typical message")
                .unwrap(),
        );
    });
    time("start_invocation+finish_invocation", 400, || {
        let id = store
            .start_invocation(&tool.id, version, Some(&sid), Some(&run), None, "{}")
            .unwrap();
        store
            .finish_invocation(&id, &tool.id, "success", "t", "{}", "", 5, 200)
            .unwrap();
    });
    time("bump_run_steps", 400, || {
        std::hint::black_box(store.bump_run_steps(&run).unwrap());
    });
    time("list_sessions", 400, || {
        std::hint::black_box(store.list_sessions().unwrap());
    });
    time("list_messages", 400, || {
        std::hint::black_box(store.list_messages(&sid).unwrap());
    });
    time("search_sessions", 200, || {
        std::hint::black_box(store.search_sessions("typical", 20).unwrap());
    });
}

#[test]
fn tool_summary_groups_invocations_and_windowed_success_by_registry() {
    let db = temp_db("tool-summary");
    let store = Store::open(&db).unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let session = store
        .create_session(Some("summary fixture".into()))
        .unwrap()
        .id;
    let (tool, version) = store
        .create_tool_version(
            "summary_fixture",
            "summary fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(){}",
            &caps,
            64,
            "test author",
        )
        .unwrap();
    for (status, tag) in [("success", ""), ("failure", "validation"), ("denied", "")] {
        store
            .record_invocation(
                &tool.id,
                version,
                Some(&session),
                None,
                None,
                status,
                tag,
                "{}",
                "",
                "",
                1,
                200,
            )
            .unwrap();
    }

    let listed = store.list_tool_summaries(false).unwrap();
    let summary = listed.iter().find(|row| row.id == tool.id).unwrap();
    assert_eq!(summary.invocations, 3);
    assert_eq!(summary.success_rate, Some(0.5));
    assert_eq!(summary.author, "test author");
    assert!(summary.last_used_at.is_some());
    assert_eq!(summary.capabilities, Vec::<String>::new());
    let windowed = store.windowed_successes(2).unwrap();
    assert_eq!(windowed[&tool.id], (2, Some(0.5)));
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn registry_rollup_migration_backfills_existing_invocations() {
    let db = temp_db("registry-rollup-backfill");
    let store = Store::open(&db).unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let session = store
        .create_session(Some("rollup migration fixture".into()))
        .unwrap()
        .id;
    let (tool, version) = store
        .create_tool_version(
            "rollup_migration_fixture",
            "rollup migration fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(){}",
            &caps,
            64,
            "test author",
        )
        .unwrap();
    for (status, tag) in [("success", ""), ("failure", "validation")] {
        store
            .record_invocation(
                &tool.id,
                version,
                Some(&session),
                None,
                None,
                status,
                tag,
                "{}",
                "",
                "",
                1,
                100,
            )
            .unwrap();
    }
    drop(store);

    let connection = Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "DROP TRIGGER tool_invocation_summary_insert;
             DROP TRIGGER tool_invocation_summary_update;
             DROP TRIGGER tool_invocation_summary_delete;
             DROP TRIGGER tool_invocation_sessions_insert;
             DROP TRIGGER tool_invocation_sessions_delete;
             DROP TABLE tool_invocation_sessions;
             DROP TABLE tool_invocation_summary;
             DROP INDEX idx_inv_tool_created;
             DROP TABLE messages_unicode_fts;
             PRAGMA user_version=78;",
        )
        .unwrap();
    drop(connection);

    let store = Store::open(&db).unwrap();
    let migrated = store.list_tool_summaries(false).unwrap();
    let summary = migrated.iter().find(|row| row.id == tool.id).unwrap();
    assert_eq!(summary.invocations, 2);
    assert_eq!(summary.success_rate, Some(0.5));
    assert_eq!(summary.author, "test author");
    assert!(summary.last_used_at.is_some());
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn tool_definitions_exclude_tools_without_a_current_version() {
    let db = temp_db("missing-current-tool-version");
    let store = Store::open(&db).unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let (valid, _) = store
        .create_tool_version(
            "valid_current_version_fixture",
            "valid current version fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(){}",
            &caps,
            64,
            "test",
        )
        .unwrap();
    let (dangling, _) = store
        .create_tool_version(
            "missing_current_version_fixture",
            "missing current version fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(){}",
            &caps,
            64,
            "test",
        )
        .unwrap();
    drop(store);

    let connection = Connection::open(&db).unwrap();
    connection
        .execute(
            "UPDATE tools SET current_version=999 WHERE id=?1",
            params![&dangling.id],
        )
        .unwrap();
    drop(connection);

    let store = Store::open(&db).unwrap();
    let listed = store.list_tool_summaries(false).unwrap();
    assert!(listed.iter().any(|tool| tool.id == dangling.id));
    let definitions = formless_core::tools::tool_definitions(&store, None, 40).unwrap();
    assert!(definitions
        .iter()
        .any(|definition| definition["function"]["name"].as_str() == Some(valid.name.as_str())));
    assert!(!definitions.iter().any(|definition| {
        definition["function"]["name"].as_str() == Some(dangling.name.as_str())
    }));
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn current_tools_skip_tools_with_a_missing_current_version() {
    let db = temp_db("current-tools-missing-version");
    let store = Store::open(&db).unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let (valid, _) = store
        .create_tool_version(
            "valid_current_tools_fixture",
            "valid current Tools fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(){}",
            &caps,
            64,
            "test",
        )
        .unwrap();
    let (dangling, _) = store
        .create_tool_version(
            "dangling_current_tools_fixture",
            "dangling current Tools fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(){}",
            &caps,
            64,
            "test",
        )
        .unwrap();
    drop(store);

    let connection = Connection::open(&db).unwrap();
    connection
        .execute(
            "UPDATE tools SET current_version=0 WHERE id=?1",
            params![&dangling.id],
        )
        .unwrap();
    drop(connection);

    let store = Store::open(&db).unwrap();
    assert!(store.get_tool_current(&dangling.id).unwrap().is_none());
    assert!(store.set_approval(&dangling.id, &caps, 64).is_err());
    let current = store.current_tools().unwrap();
    assert!(current.iter().any(|(tool, _)| tool.id == valid.id));
    assert!(!current.iter().any(|(tool, _)| tool.id == dangling.id));
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn failed_tool_commit_rolls_back_and_releases_the_writer() {
    let db = temp_db("tool-commit-rollback");
    let store = Store::open(&db).unwrap();
    let second_writer = Connection::open(&db).unwrap();
    second_writer
        .execute_batch(
            "PRAGMA busy_timeout=0;
             CREATE TABLE tool_commit_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE tool_commit_child(
                 parent_id INTEGER REFERENCES tool_commit_parent(id) DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TRIGGER fail_tool_commit AFTER INSERT ON tool_versions
             BEGIN INSERT INTO tool_commit_child VALUES(1); END;",
        )
        .unwrap();

    let name = "tool_commit_rollback_fixture";
    let error = store
        .create_tool_version(
            name,
            "commit error fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(){}",
            &formless_runtime::Capabilities::default(),
            64,
            "test",
        )
        .unwrap_err();
    assert!(error.to_string().contains("FOREIGN KEY constraint failed"));

    // Check both properties while the original writer connection is still open.
    let leftover = store
        .list_tools(false)
        .unwrap()
        .iter()
        .any(|tool| tool.name == name);
    let second_write = second_writer.execute_batch("BEGIN IMMEDIATE; COMMIT;");

    drop(second_writer);
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();

    assert!(
        !leftover && second_write.is_ok(),
        "failed COMMIT left a partial Tool: {leftover}; second writer: {second_write:?}"
    );
}

#[test]
fn windowed_successes_ignores_retired_and_attention_tools() {
    let db = temp_db("windowed-eligible-tools");
    let store = Store::open(&db).unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let session = store
        .create_session(Some("windowed fixture".into()))
        .unwrap()
        .id;
    let mut ids = Vec::new();
    for name in ["windowed_active", "windowed_retired", "windowed_attention"] {
        let (tool, version) = store
            .create_tool_version(
                name,
                name,
                r#"{"type":"object"}"#,
                "{}",
                "function run(){}",
                &caps,
                64,
                "test",
            )
            .unwrap();
        store
            .record_invocation(
                &tool.id,
                version,
                Some(&session),
                None,
                None,
                "failure",
                "",
                "{}",
                "",
                "",
                1,
                100,
            )
            .unwrap();
        ids.push(tool.id);
    }
    drop(store);

    let connection = Connection::open(&db).unwrap();
    connection
        .execute("UPDATE tools SET retired=1 WHERE id=?1", params![&ids[1]])
        .unwrap();
    connection
        .execute(
            "UPDATE tools SET needs_attention=1 WHERE id=?1",
            params![&ids[2]],
        )
        .unwrap();
    drop(connection);

    let store = Store::open(&db).unwrap();
    let windowed = store.windowed_successes(1).unwrap();
    assert!(windowed.contains_key(&ids[0]));
    assert!(!windowed.contains_key(&ids[1]));
    assert!(!windowed.contains_key(&ids[2]));
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
#[ignore = "release-mode scale check for the registry summary hot path"]
fn registry_summary_and_tool_definitions_meet_the_500_by_200_budget() {
    const TOOLS: usize = 500;
    const INVOCATIONS_PER_TOOL: usize = 200;
    let db = temp_db("registry-scale");
    let store = Store::open(&db).unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let session_id = store
        .create_session(Some("registry scale fixture".into()))
        .unwrap()
        .id;
    let mut tools = Vec::with_capacity(TOOLS);
    for index in 0..TOOLS {
        let (tool, version) = store
            .create_tool_version(
                &format!("registry_scale_{index:03}"),
                "synthetic registry fixture",
                r#"{"type":"object"}"#,
                "{}",
                "function run(){}",
                &caps,
                64,
                "benchmark",
            )
            .unwrap();
        tools.push((tool.id, version));
    }
    drop(store);

    let mut connection = Connection::open(&db).unwrap();
    let transaction = connection.unchecked_transaction().unwrap();
    {
        let mut insert = transaction
            .prepare_cached(
                "INSERT INTO invocations(id,tool_id,version,session_id,status,tag,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6,'2026-01-01T00:00:00+00:00')",
            )
            .unwrap();
        for (tool_index, (tool_id, version)) in tools.iter().enumerate() {
            for invocation_index in 0..INVOCATIONS_PER_TOOL {
                let status = if invocation_index % 2 == 0 {
                    "success"
                } else {
                    "failure"
                };
                insert
                    .execute(params![
                        format!("scale-{tool_index}-{invocation_index}"),
                        tool_id,
                        version,
                        &session_id,
                        status,
                        "",
                    ])
                    .unwrap();
            }
        }
    }
    transaction.commit().unwrap();
    drop(connection);

    let store = Store::open(&db).unwrap();
    let started = std::time::Instant::now();
    let listed = store.list_tool_summaries(false).unwrap();
    let list_elapsed = started.elapsed();
    let definitions_started = std::time::Instant::now();
    let definitions = formless_core::tools::tool_definitions(&store, None, 40).unwrap();
    let definitions_elapsed = definitions_started.elapsed();
    let elapsed = started.elapsed();

    assert_eq!(listed.len(), TOOLS);
    assert!(listed
        .iter()
        .all(|tool| tool.invocations == INVOCATIONS_PER_TOOL as i64));
    assert!(definitions.len() >= 40);
    println!("500 Tools × 200 invocations: list {list_elapsed:?}, tool_definitions {definitions_elapsed:?}, total {elapsed:?}");
    assert!(
        elapsed < std::time::Duration::from_millis(25),
        "registry list + definitions took {elapsed:?}, expected under 25ms in release"
    );
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}
