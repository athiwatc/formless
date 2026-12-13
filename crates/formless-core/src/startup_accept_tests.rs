use super::*;
use std::time::{Duration, Instant};

const EXPIRED: usize = 512;
const STAMP: &str = "2000-01-01T00:00:00+00:00";

fn fixture() -> (std::path::PathBuf, Paths) {
    let root = std::env::temp_dir().join(format!("fl-startup-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut config = Config::default();
    config.provider.base_url = "http://127.0.0.1:1".into();
    config.save(&paths).unwrap();
    drop(Store::open(&paths.db_file()).unwrap());
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    // The v85 usage table, singleton and triggers already exist. Replaying
    // their IF NOT EXISTS / OR IGNORE setup requires a real migration backup
    // without changing the schema or any Tool store data.
    db.execute_batch(
        "CREATE TABLE fixture_payload(body BLOB NOT NULL);
        INSERT INTO fixture_payload VALUES (zeroblob(16777216));
        PRAGMA user_version=84;",
    )
    .unwrap();
    db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < ?1)
         INSERT INTO sessions(id,name,created_at,updated_at,deleted_at)
         SELECT printf('expired-%04d',i),'expired',?2,?2,?2 FROM n",
        rusqlite::params![EXPIRED, STAMP],
    )
    .unwrap();
    (root, paths)
}

async fn ping(paths: &Paths) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut client = loop {
            #[cfg(unix)]
            let connection = tokio::net::UnixStream::connect(paths.socket_path()).await;
            #[cfg(windows)]
            let connection =
                tokio::net::windows::named_pipe::ClientOptions::new().open(paths.pipe_name());
            if let Ok(stream) = connection {
                break stream;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let request = RequestEnvelope {
            id: 1,
            protocol: PROTOCOL_VERSION,
            request: Request::Ping,
        };
        let mut line = serde_json::to_vec(&request).unwrap();
        line.push(b'\n');
        client.write_all(&line).await.unwrap();
        let response = read_frame(&mut BufReader::new(client), 65536)
            .await
            .unwrap()
            .unwrap();
        let reply: ServerMessage = serde_json::from_str(&response).unwrap();
        assert!(matches!(
            reply,
            ServerMessage::Response {
                id: 1,
                ok: true,
                ..
            }
        ));
    })
    .await
    .expect("first Ping waited for expired-session cleanup");
}

#[tokio::test(flavor = "multi_thread")]
async fn first_ping_succeeds_while_all_expired_deletions_are_blocked() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture();
    {
        let store = rusqlite::Connection::open(paths.db_file()).unwrap();
        store.execute("INSERT INTO pending_handles(handle,session_id,tool_name,created_at) VALUES('old','expired-0001','test',?1)", [STAMP]).unwrap();
    }
    let started = Instant::now();
    let daemon = Arc::new(Daemon::new_for_serving(paths.clone()).unwrap());
    assert_eq!(
        daemon
            .with_reader(|st| st.pending_handle("old"))
            .unwrap()
            .unwrap()
            .1,
        "pending"
    );
    daemon
        .with_store(|st| st.add_pending_handle("new", "expired-0001", "test"))
        .unwrap();
    let gate = daemon.session_purge.lock().await;
    let server = tokio::spawn(daemon.clone().serve());
    ping(&paths).await;
    eprintln!(
        "first Ping with {EXPIRED} blocked deletions and 16 MiB payload: {:?}",
        started.elapsed()
    );
    assert_eq!(
        daemon
            .with_reader(|st| st.sessions_deleted_before(STAMP))
            .unwrap()
            .len(),
        EXPIRED
    );

    let status = daemon.handle(Request::Status).await.unwrap();
    for phase in [
        "database_open",
        "migration_steps",
        "migration_backup",
        "orphan_recovery",
        "first_accept_since_start",
    ] {
        assert!(status["startup_phases_ms"][phase].is_u64(), "{phase}");
    }

    daemon.finish_restart_notes().await.unwrap();
    assert_eq!(
        daemon
            .with_reader(|st| st.pending_handle("old"))
            .unwrap()
            .unwrap()
            .1,
        "interrupted"
    );
    assert_eq!(
        daemon
            .with_reader(|st| st.pending_handle("new"))
            .unwrap()
            .unwrap()
            .1,
        "pending"
    );

    // Simulate a restored and re-deleted row after the startup scan. Its old
    // timer must not consume the new undo window.
    let id = "expired-0001";
    let new_stamp = daemon
        .with_store(|st| {
            st.restore_session(id)?;
            st.mark_session_deleted(id)
        })
        .unwrap()
        .unwrap();
    assert_ne!(new_stamp, STAMP);
    drop(gate);
    daemon
        .purge_session_if_still_deleted(id, STAMP)
        .await
        .unwrap();
    assert!(daemon
        .with_reader(|st| st.session_deletion_matches(id, &new_stamp))
        .unwrap());
    // Let the startup sweep finish: every other expired row must be gone
    // and the restored Session must retain its new undo window.
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let complete = {
                let phases = daemon.startup_phases.locked();
                phases.contains_key("expired_session_purge") && phases.contains_key("mcp_sync")
            };
            if complete {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("startup cleanup and discovery should finish");
    let status = daemon.handle(Request::Status).await.unwrap();
    for phase in ["restart_notes", "expired_session_purge", "mcp_sync"] {
        assert!(status["startup_phases_ms"][phase].is_u64(), "{phase}");
    }
    assert!(daemon
        .with_reader(|st| st.sessions_deleted_before(STAMP))
        .unwrap()
        .is_empty());
    assert!(daemon
        .with_reader(|st| st.session_deletion_matches(id, &new_stamp))
        .unwrap());
    daemon.request_shutdown();
    server.await.unwrap().unwrap();
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_restart_note_allows_diagnostics_and_shutdown_then_retries_once() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-restart-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    Config::default().save(&paths).unwrap();
    let id = {
        let store = Store::open(&paths.db_file()).unwrap();
        let id = store.create_session(None).unwrap().id;
        store.add_pending_handle("old", &id, "fixture").unwrap();
        id
    };
    let daemon = Arc::new(Daemon::new_for_serving(paths.clone()).unwrap());
    let fixture = rusqlite::Connection::open(paths.db_file()).unwrap();
    fixture
        .execute_batch(
            "CREATE TRIGGER reject_restart BEFORE INSERT ON messages
         WHEN NEW.role='system-note' BEGIN SELECT RAISE(ABORT, 'fixture restart failure'); END;",
        )
        .unwrap();
    let transcript = || Request::GetSession { id: id.clone() };
    let error = daemon.handle(transcript()).await.unwrap_err();
    assert!(format!("{error:#}").contains("fixture restart failure"));
    // Check routing only; no live Topic attempt or capability is required.
    assert!(needs_restart_notes(&Request::TopicMcp {
        request: TopicMcpRequest {
            attempt_id: "fixture".into(),
            capability_token: String::new(),
            operation: TopicMcpOperation::ReadConversation {
                session_id: id.clone(),
            },
        },
    }));
    // These writers must not make a partial change ahead of the notice.
    for request in [
        Request::SetSessionCwd {
            id: id.clone(),
            cwd: Some(root.to_string_lossy().into_owned()),
        },
        Request::CommentReviewHunk {
            review_id: "fixture".into(),
            file_id: "fixture".into(),
            hunk_id: "fixture".into(),
            expected_hash: "fixture".into(),
            comment: "fixture".into(),
        },
        Request::SaveCanvasVersion {
            session_id: id.clone(),
            canvas_id: "fixture".into(),
            expected_head_version_id: "fixture".into(),
            content: "fixture".into(),
            restore_from_version_id: None,
        },
    ] {
        let error = daemon.handle(request).await.unwrap_err();
        assert!(format!("{error:#}").contains("fixture restart failure"));
    }
    assert!(daemon
        .with_reader(|st| st.get_session(&id))
        .unwrap()
        .unwrap()
        .cwd
        .is_none());
    assert!(daemon
        .with_reader(|st| st.list_messages(&id))
        .unwrap()
        .is_empty());

    // Hold the recovery lock too: none of these requests should even queue
    // behind restart work, regardless of whether the DB error is transient.
    daemon
        .with_store(|st| st.mark_session_deleted(&id))
        .unwrap()
        .unwrap();
    let gate = daemon.restart_handles.lock().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        for request in [
            Request::RestoreSession { id: id.clone() },
            Request::RenameSession {
                id: id.clone(),
                name: "still editable".into(),
            },
            Request::Ping,
            Request::Status,
            Request::GetSettings,
            Request::ListTools,
            Request::StorageUsage,
        ] {
            daemon.handle(request).await.unwrap();
        }
        // The independent maintenance-idle check still sees the pending
        // handle. Do not weaken that guard to make a recovery action pass.
        let busy = daemon
            .handle(Request::Gc { dry_run: true })
            .await
            .unwrap_err();
        assert_eq!(
            busy.downcast_ref::<RequestFailure>().unwrap().code,
            codes::BUSY
        );
        let reply = daemon.handle(Request::Shutdown).await.unwrap();
        assert_eq!(reply["shutting_down"], true);
        daemon.shutdown.cancelled().await;
    })
    .await
    .expect("administration waited on restart recovery");
    drop(gate);
    drop(daemon);

    fixture
        .execute_batch("DROP TRIGGER reject_restart;")
        .unwrap();
    drop(fixture);
    let daemon = Arc::new(Daemon::new_for_serving(paths).unwrap());
    let (left, right) = tokio::join!(daemon.handle(transcript()), daemon.handle(transcript()));
    left.unwrap();
    right.unwrap();
    assert_eq!(
        daemon
            .with_reader(|st| st.list_messages(&id))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        daemon
            .with_reader(|st| st.pending_handle("old"))
            .unwrap()
            .unwrap()
            .1,
        "interrupted"
    );
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

/// Compare the old serial-purge ordering with the production startup path
/// against identical synthetic databases. Timings depend on the machine.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "manual cold-start timing comparison"
)]
async fn measure_time_to_first_ping_before_and_after_deferring_the_purge() {
    use std::io::Write as _;
    let _env = crate::credential_env::EnvGuard::isolated();
    for serial_purge in [true, false] {
        let (root, paths) = fixture();
        let db_bytes = std::fs::metadata(paths.db_file()).unwrap().len();
        assert!(db_bytes >= 16 * 1024 * 1024);
        let started = Instant::now();
        let daemon = Arc::new(Daemon::new_for_serving(paths.clone()).unwrap());
        if serial_purge {
            daemon.purge_expired_deleted_sessions().await.unwrap();
        }
        // Hold cleanup constant after serve starts. Assert order, not a speed
        // ratio: these timings include scheduling and filesystem noise.
        let gate = daemon.session_purge.lock().await;
        let server = tokio::spawn(daemon.clone().serve());
        ping(&paths).await;
        let elapsed = started.elapsed().as_millis();
        let remaining = daemon
            .with_reader(|st| st.sessions_deleted_before(STAMP))
            .unwrap()
            .len();
        assert_eq!(remaining, if serial_purge { 0 } else { EXPIRED });
        writeln!(
            std::io::stderr().lock(),
            "serial_purge={serial_purge} database_bytes={db_bytes} expired_sessions={EXPIRED} remaining_at_ping={remaining} first_ping_ms={elapsed}",
        ).unwrap();
        daemon.request_shutdown();
        server.await.unwrap().unwrap();
        drop(gate);
        drop(daemon);
        std::fs::remove_dir_all(root).unwrap();
    }
}
