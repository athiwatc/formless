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
    // All current columns are present, so replaying the v84 column check is
    // a no-op that still requires a real pre-migration backup.
    db.execute_batch(
        "CREATE TABLE fixture_payload(body BLOB NOT NULL);
        INSERT INTO fixture_payload VALUES (zeroblob(16777216));
        PRAGMA user_version=83;",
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
    daemon.request_shutdown();
    server.await.unwrap().unwrap();
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

/// Compare the old serial-purge ordering with the production startup path
/// against identical synthetic databases. Timings depend on the machine.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual cold-start timing comparison"]
async fn measure_time_to_first_ping_before_and_after_deferring_the_purge() {
    let _env = crate::credential_env::EnvGuard::isolated();
    for serial_purge in [true, false] {
        let (root, paths) = fixture();
        let db_bytes = std::fs::metadata(paths.db_file()).unwrap().len();
        let started = Instant::now();
        let daemon = Arc::new(Daemon::new_for_serving(paths.clone()).unwrap());
        if serial_purge {
            daemon.purge_expired_deleted_sessions().await.unwrap();
        }
        let server = tokio::spawn(daemon.clone().serve());
        ping(&paths).await;
        eprintln!(
            "serial_purge={serial_purge} database_bytes={db_bytes} expired_sessions={EXPIRED} first_ping_ms={}",
            started.elapsed().as_millis()
        );
        daemon.request_shutdown();
        server.await.unwrap().unwrap();
        drop(daemon);
        std::fs::remove_dir_all(root).unwrap();
    }
}
