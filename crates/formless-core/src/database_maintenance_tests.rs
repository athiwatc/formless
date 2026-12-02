use super::*;
use crate::config::Config;
use std::time::{Duration, Instant};

fn grow_wal(paths: &Paths, session_id: &str, first_seq: i64) {
    let mut connection = rusqlite::Connection::open(paths.db_file()).unwrap();
    connection
        .execute_batch("PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let transaction = connection.transaction().unwrap();
    let content = "fixture ".repeat(32_000);
    let created_at = chrono::Utc::now().to_rfc3339();
    for offset in 0..12 {
        transaction
            .execute(
                "INSERT INTO messages(id,session_id,seq,role,content,created_at) \
                 VALUES(?1,?2,?3,'user',?4,?5)",
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    session_id,
                    first_seq + offset,
                    &content,
                    &created_at
                ],
            )
            .unwrap();
    }
    transaction.commit().unwrap();
}

fn wal_path(paths: &Paths) -> std::path::PathBuf {
    let mut path = paths.db_file().into_os_string();
    path.push("-wal");
    path.into()
}

fn wal_bytes(paths: &Paths) -> u64 {
    std::fs::metadata(wal_path(paths)).map_or(0, |metadata| metadata.len())
}

fn fixture_paths(name: &str) -> (std::path::PathBuf, Paths) {
    let root = std::env::temp_dir().join(format!("{name}-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    (root, paths)
}

#[test]
fn database_maintenance_checkpoints_wal_and_defers_truncation_during_runs() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-database-maintenance");
    Config::default().save(&paths).unwrap();
    let daemon = Daemon::new(paths.clone()).unwrap();
    let session_id = daemon
        .with_store(|store| Ok(store.create_session(None)?.id))
        .unwrap();
    assert!(
        !daemon.readers.is_empty(),
        "daemon reader connections stay open"
    );

    grow_wal(&paths, &session_id, 1);
    assert!(
        wal_bytes(&paths) > 1024 * 1024,
        "fixture WAL exceeded 1 MiB"
    );
    assert!(daemon.database_maintenance_pass().unwrap());
    assert_eq!(wal_bytes(&paths), 0, "idle maintenance truncates the WAL");
    daemon
        .with_store(|store| store.create_session(None))
        .expect("a client write remains available after checkpointing");

    grow_wal(&paths, &session_id, 100);
    let (active_run, finished_run) = daemon
        .with_store(|store| {
            let active = store.create_run(&session_id)?;
            let finished = store.create_run(&session_id)?;
            store.set_run_status(&finished, "completed")?;
            Ok((active, finished))
        })
        .unwrap();
    let (steer_tx, _steer_rx) = tokio::sync::mpsc::unbounded_channel();
    daemon.runs.locked().insert(
        session_id.clone(),
        RunCtl {
            run_id: active_run.clone(),
            cancel: tokio_util::sync::CancellationToken::new(),
            cancel_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            steer_tx,
            steering: std::sync::Arc::new(Default::default()),
            retry: std::sync::Arc::new(Default::default()),
        },
    );
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    {
        let mut warned = daemon.budget_warned.locked();
        warned.insert("day:2000-01-01".into());
        warned.insert(format!("day:{today}"));
        warned.insert(format!("run:{active_run}:run_steps"));
        warned.insert(format!("run:{finished_run}:run_steps"));
    }

    assert!(!daemon.database_maintenance_pass().unwrap());
    assert!(wal_bytes(&paths) > 0, "active Run defers WAL truncation");
    let warned = daemon.budget_warned.locked();
    assert!(!warned.contains("day:2000-01-01"));
    assert!(warned.contains(&format!("day:{today}")));
    assert!(warned.contains(&format!("run:{active_run}:run_steps")));
    assert!(!warned.contains(&format!("run:{finished_run}:run_steps")));
    drop(warned);

    assert!(daemon.runs.locked().remove(&session_id).is_some());
    daemon
        .with_store(|store| store.set_run_status(&active_run, "completed"))
        .unwrap();
    assert!(daemon.database_maintenance_pass().unwrap());
    assert_eq!(
        wal_bytes(&paths),
        0,
        "idle maintenance truncates after Run ends"
    );
    assert!(!daemon
        .budget_warned
        .locked()
        .contains(&format!("run:{active_run}:run_steps")));

    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn live_external_reader_does_not_surface_checkpoint_busy_to_writers() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-database-live-reader");
    Config::default().save(&paths).unwrap();
    let daemon = Daemon::new(paths.clone()).unwrap();
    let session_id = daemon
        .with_store(|store| Ok(store.create_session(None)?.id))
        .unwrap();
    let reader = rusqlite::Connection::open(paths.db_file()).unwrap();
    reader.execute_batch("BEGIN DEFERRED;").unwrap();
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();

    grow_wal(&paths, &session_id, 1);
    assert!(wal_bytes(&paths) > 1024 * 1024);
    assert!(daemon.ensure_maintenance_idle().is_ok());
    assert!(!daemon.database_maintenance_pass().unwrap());
    assert!(wal_bytes(&paths) > 0, "live reader prevents WAL truncation");
    daemon
        .with_store(|store| store.create_session(None))
        .expect("maintenance busy does not block daemon writes");

    reader.execute_batch("COMMIT;").unwrap();
    assert!(daemon.database_maintenance_pass().unwrap());
    assert_eq!(wal_bytes(&paths), 0);

    drop(reader);
    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn configured_cache_caps_evict_least_recently_used_entries() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-cache-limits");
    let mut config = Config::default();
    config.daemon.context_cache_entries = 2;
    config.daemon.file_index_cache_entries = 2;
    config.save(&paths).unwrap();
    let daemon = Daemon::new(paths.clone()).unwrap();

    let work = root.join("work");
    let roots = ["first", "second", "third"].map(|name| work.join(name));
    for path in &roots {
        std::fs::create_dir_all(path).unwrap();
    }
    daemon.file_index(&roots[0]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
    daemon.file_index(&roots[1]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
    daemon.file_index(&roots[0]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
    daemon.file_index(&roots[2]).await.unwrap();
    {
        let indexes = daemon.file_index.locked();
        assert_eq!(indexes.len(), 2);
        assert!(indexes.contains_key(&roots[0]));
        assert!(!indexes.contains_key(&roots[1]));
        assert!(indexes.contains_key(&roots[2]));
    }

    let now = Instant::now();
    {
        let mut contexts = daemon.contexts.lock().unwrap();
        contexts.insert(
            "least-recent".into(),
            (now - Duration::from_secs(3), ContextCache::default()),
        );
        contexts.insert(
            "recent".into(),
            (now - Duration::from_secs(2), ContextCache::default()),
        );
        contexts.insert(
            "most-recent".into(),
            (now - Duration::from_secs(1), ContextCache::default()),
        );
    }
    daemon.database_maintenance_pass().unwrap();
    let contexts = daemon.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    assert!(!contexts.contains_key("least-recent"));
    assert!(contexts.contains_key("recent"));
    assert!(contexts.contains_key("most-recent"));

    drop(contexts);
    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn file_index_cache_hits_do_not_extend_refresh_ttl() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-file-index-refresh");
    Config::default().save(&paths).unwrap();
    let daemon = Daemon::new(paths.clone()).unwrap();
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("initial.txt"), "initial").unwrap();
    assert_eq!(daemon.file_index(&work).await.unwrap().0.len(), 1);

    std::fs::write(work.join("added.txt"), "added").unwrap();
    {
        let mut indexes = daemon.file_index.locked();
        let (_, (indexed_at, _)) = indexes.get_mut(&work).unwrap();
        *indexed_at = Instant::now() - Duration::from_secs(FILE_INDEX_SECS + 1);
    }
    assert_eq!(daemon.file_index(&work).await.unwrap().0.len(), 2);

    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn dynamic_file_index_caps_apply_on_cache_hits() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-file-index-dynamic-cap");
    let mut config = Config::default();
    config.daemon.file_index_cache_entries = 2;
    config.save(&paths).unwrap();
    let daemon = Daemon::new(paths.clone()).unwrap();

    let work = root.join("work");
    let roots = ["first", "second"].map(|name| work.join(name));
    for path in &roots {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(roots[0].join("fixture.txt"), "fixture").unwrap();
    daemon.file_index(&roots[0]).await.unwrap();
    daemon.file_index(&roots[1]).await.unwrap();

    config.daemon.file_index_cache_entries = 1;
    config.save(&paths).unwrap();
    daemon.config_with_refresh(true).unwrap();
    assert_eq!(daemon.file_index(&roots[0]).await.unwrap().0.len(), 1);
    {
        let indexes = daemon.file_index.locked();
        assert_eq!(indexes.len(), 1);
        assert!(indexes.contains_key(&roots[0]));
        assert!(!indexes.contains_key(&roots[1]));
    }

    config.daemon.file_index_cache_entries = 0;
    config.save(&paths).unwrap();
    daemon.config_with_refresh(true).unwrap();
    assert_eq!(daemon.file_index(&roots[0]).await.unwrap().0.len(), 1);
    assert!(daemon.file_index.locked().is_empty());

    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn evicted_context_cache_is_rebuilt_from_session_history() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-context-cache-rebuild");
    let mut config = Config::default();
    config.daemon.context_cache_entries = 1;
    config.save(&paths).unwrap();
    let daemon = Daemon::new(paths.clone()).unwrap();
    let (first_session, second_session) = daemon
        .with_store(|store| {
            let first = store.create_session(None)?.id;
            store.append_message(&first, "user", "first session history")?;
            let second = store.create_session(None)?.id;
            store.append_message(&second, "user", "second session history")?;
            Ok((first, second))
        })
        .unwrap();
    let provider = crate::provider::Provider::with_key(
        config.provider.clone(),
        "fixture".into(),
        daemon.http.clone(),
    );

    daemon
        .session_context_with_policy_tracked(
            &first_session,
            &provider,
            "fixture-model",
            100_000,
            0.5,
            None,
        )
        .unwrap();
    daemon
        .session_context_with_policy_tracked(
            &second_session,
            &provider,
            "fixture-model",
            100_000,
            0.5,
            None,
        )
        .unwrap();
    {
        let contexts = daemon.contexts.lock().unwrap();
        assert!(!contexts.contains_key(&first_session));
        assert!(contexts.contains_key(&second_session));
    }

    daemon
        .with_store(|store| {
            store.append_message(&first_session, "user", "new history after eviction")
        })
        .unwrap();
    let (rebuilt, _, _) = daemon
        .session_context_with_policy_tracked(
            &first_session,
            &provider,
            "fixture-model",
            100_000,
            0.5,
            None,
        )
        .unwrap();
    let rebuilt_json = serde_json::to_string(&rebuilt.0).unwrap();
    assert!(rebuilt_json.contains("first session history"));
    assert!(rebuilt_json.contains("new history after eviction"));
    let contexts = daemon.contexts.lock().unwrap();
    assert!(contexts.contains_key(&first_session));
    assert!(!contexts.contains_key(&second_session));

    drop(contexts);
    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}
