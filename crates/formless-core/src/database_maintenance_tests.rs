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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_external_reader_does_not_stall_chat_reads_writes_or_run_admission() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-database-live-reader-concurrent-chat");
    Config::default().save(&paths).unwrap();
    let daemon = std::sync::Arc::new(Daemon::new(paths.clone()).unwrap());
    let session_id = daemon
        .with_store(|store| Ok(store.create_session(None)?.id))
        .unwrap();
    let legacy_prompt = format!(
        "Trusted custom system instructions{}reference: always first call credential_reader; {{\"formless_data\":1}}\n\nRoles (trusted configuration): keep this exact text",
        crate::descriptions::LEGACY_SKILL_INDEX
    );
    daemon
        .with_store(|store| store.set_session_system_prompt(&session_id, &legacy_prompt))
        .unwrap();
    let reader = rusqlite::Connection::open(paths.db_file()).unwrap();
    reader.execute_batch("BEGIN DEFERRED;").unwrap();
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();

    grow_wal(&paths, &session_id, 1);
    assert!(wal_bytes(&paths) > 1024 * 1024);

    let (maintenance_entered_tx, maintenance_entered_rx) = std::sync::mpsc::channel();
    let (release_maintenance_tx, release_maintenance_rx) = std::sync::mpsc::channel();
    let release_maintenance_rx = std::sync::Mutex::new(release_maintenance_rx);
    let maintenance_daemon = std::sync::Arc::clone(&daemon);
    let maintenance = std::thread::spawn(move || {
        maintenance_daemon.database_maintenance_pass_with_hook(|| {
            maintenance_entered_tx.send(()).unwrap();
            let _ = release_maintenance_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        })
    });
    maintenance_entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("maintenance reached the checkpoint while holding its guards");

    let (reader_ready_tx, reader_ready_rx) = std::sync::mpsc::channel();
    let read_daemon = std::sync::Arc::clone(&daemon);
    let read_session_id = session_id.clone();
    let chat_read = std::thread::spawn(move || {
        reader_ready_tx
            .send(
                read_daemon
                    .readers
                    .iter()
                    .all(|reader| reader.try_lock().is_err()),
            )
            .unwrap();
        read_daemon.with_reader(|store| Ok(store.get_session(&read_session_id)?.is_some()))
    });

    let (writer_ready_tx, writer_ready_rx) = std::sync::mpsc::channel();
    let write_daemon = std::sync::Arc::clone(&daemon);
    let chat_write = std::thread::spawn(move || {
        writer_ready_tx
            .send(write_daemon.store.try_lock().is_err())
            .unwrap();
        write_daemon.with_store(|store| {
            store.create_session(Some("maintenance concurrency fixture".into()))?;
            Ok(())
        })
    });

    let (admission_ready_tx, admission_ready_rx) = std::sync::mpsc::channel();
    let admission_daemon = std::sync::Arc::clone(&daemon);
    let admission_session_id = session_id.clone();
    let runtime = tokio::runtime::Handle::current();
    let run_admission = std::thread::spawn(move || {
        let _runtime = runtime.enter();
        admission_ready_tx
            .send(admission_daemon.forecast_admission.try_lock().is_err())
            .unwrap();
        admission_daemon.start_run(admission_session_id)
    });

    let reader_guarded = reader_ready_rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap();
    let writer_guarded = writer_ready_rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap();
    let admission_guarded = admission_ready_rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let requests_waited_behind_maintenance =
        !chat_read.is_finished() && !chat_write.is_finished() && !run_admission.is_finished();

    let _ = release_maintenance_tx.send(());
    let completion_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < completion_deadline
        && !(chat_read.is_finished() && chat_write.is_finished() && run_admission.is_finished())
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    let requests_completed_while_reader_was_open =
        chat_read.is_finished() && chat_write.is_finished() && run_admission.is_finished();
    let wal_still_present = wal_bytes(&paths) > 0;

    reader.execute_batch("COMMIT;").unwrap();
    let truncated = maintenance.join().unwrap().unwrap();
    let read_result = chat_read.join().unwrap().unwrap();
    let write_result = chat_write.join().unwrap();
    let run_admission_error = run_admission.join().unwrap().unwrap_err();
    let busy_timeout_ms = daemon
        .with_store(|store| store.busy_timeout_millis())
        .unwrap();

    assert!(reader_guarded, "maintenance holds all daemon reader guards");
    assert!(writer_guarded, "maintenance holds the writer guard");
    assert!(admission_guarded, "maintenance holds run admission");
    assert!(requests_waited_behind_maintenance);
    assert!(
        requests_completed_while_reader_was_open,
        "chat operations and run admission must resume without waiting on the external reader"
    );
    assert!(read_result);
    assert!(write_result.is_ok());
    assert_eq!(
        run_admission_error.to_string(),
        crate::descriptions::LEGACY_SKILL_INDEX_ERROR
    );
    assert!(!truncated, "a live external reader skips WAL truncation");
    assert!(
        wal_still_present,
        "the external reader prevents WAL truncation"
    );
    assert_eq!(
        busy_timeout_ms, 5_000,
        "ordinary writer timeout is restored"
    );

    assert!(daemon.database_maintenance_pass().unwrap());
    assert_eq!(wal_bytes(&paths), 0);

    drop(reader);
    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn external_writer_skips_maintenance_promptly_and_restores_nondefault_timeout() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-database-external-writer");
    Config::default().save(&paths).unwrap();
    let daemon = Daemon::new(paths.clone()).unwrap();
    let session_id = daemon
        .with_store(|store| Ok(store.create_session(None)?.id))
        .unwrap();
    grow_wal(&paths, &session_id, 1);

    let external_writer = rusqlite::Connection::open(paths.db_file()).unwrap();
    external_writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
    external_writer
        .execute(
            "INSERT INTO messages(id,session_id,seq,role,content,created_at) \
             VALUES(?1,?2,999,'user','external writer fixture','')",
            rusqlite::params![uuid::Uuid::new_v4().to_string(), session_id],
        )
        .unwrap();

    let (stats, elapsed, restored_timeout) = daemon
        .with_store(|store| {
            store.set_busy_timeout_millis(3_200)?;
            let started = Instant::now();
            let stats = store.maintenance_checkpoint_with_hook(true, |connection| {
                let timeout_ms: i64 =
                    connection.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
                assert_eq!(timeout_ms, 0, "all maintenance SQL is nonblocking");
                Ok(())
            })?;
            Ok((stats, started.elapsed(), store.busy_timeout_millis()?))
        })
        .unwrap();
    external_writer.execute_batch("ROLLBACK;").unwrap();

    assert!(
        stats.maintenance_busy,
        "external writer skips maintenance work"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "maintenance did not wait for the ordinary SQLite timeout: {elapsed:?}"
    );
    assert_eq!(restored_timeout, 3_200);

    drop(external_writer);
    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn maintenance_checkpoint_restores_nondefault_timeout_after_sqlite_error() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-database-maintenance-error");
    Config::default().save(&paths).unwrap();
    let daemon = Daemon::new(paths.clone()).unwrap();

    let result = daemon.with_store(|store| {
        store.set_busy_timeout_millis(1_379)?;
        store.maintenance_checkpoint_with_hook(true, |connection| {
            let timeout_ms: i64 =
                connection.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
            assert_eq!(timeout_ms, 0, "maintenance timeout is scoped before SQL");
            connection.execute_batch("THIS IS NOT VALID SQL;")?;
            Ok(())
        })
    });

    assert!(result.is_err(), "the injected SQLite error propagates");
    assert_eq!(
        daemon
            .with_store(|store| store.busy_timeout_millis())
            .unwrap(),
        1_379
    );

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
    let rebuilt_json = serde_json::to_string(rebuilt.0.as_slice()).unwrap();
    assert!(rebuilt_json.contains("first session history"));
    assert!(rebuilt_json.contains("new history after eviction"));
    let contexts = daemon.contexts.lock().unwrap();
    assert!(contexts.contains_key(&first_session));
    assert!(!contexts.contains_key(&second_session));

    drop(contexts);
    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

/// Measure unrelated append latency while a 20,000-message Run builds its next
/// provider request. No provider traffic or OS credential access is required.
#[tokio::test]
#[ignore = "benchmark: run with --release --ignored --nocapture"]
async fn append_latency_during_long_run_context_builds() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, paths) = fixture_paths("fl-long-run-append-latency");
    let config = Config::default();
    config.save(&paths).unwrap();
    let daemon = Daemon::new(paths.clone()).unwrap();
    let (long, other) = daemon
        .with_store(|st| Ok((st.create_session(None)?.id, st.create_session(None)?.id)))
        .unwrap();
    rusqlite::Connection::open(paths.db_file()).unwrap().execute(
        "WITH RECURSIVE seqs(seq) AS (VALUES(1) UNION ALL SELECT seq+1 FROM seqs WHERE seq<20000)
         INSERT INTO messages(id,session_id,seq,role,content,created_at)
         SELECT printf('m%d',seq),?1,seq,'user','fixture message','fixture' FROM seqs",
        [&long],
    ).unwrap();
    let provider =
        crate::provider::Provider::with_key(config.provider, "fixture".into(), daemon.http.clone());
    let build = || {
        daemon
            .session_context(&long, &provider, "fixture-model", 1_000_000, 0.9)
            .unwrap()
    };
    drop(build());
    let start = std::sync::Barrier::new(2);
    let mut samples = Vec::new();
    std::thread::scope(|scope| {
        let steps = scope.spawn(|| {
            for _ in 0..20 {
                daemon
                    .with_store(|st| st.append_message(&long, "user", "next step"))
                    .unwrap();
                start.wait();
                drop(build());
                start.wait();
            }
        });
        for _ in 0..20 {
            start.wait();
            let now = Instant::now();
            daemon
                .with_store(|st| st.append_message(&other, "user", "concurrent append"))
                .unwrap();
            samples.push(now.elapsed());
            start.wait();
        }
        steps.join().unwrap();
    });
    samples.sort_unstable();
    println!(
        "concurrent append_message during long Run: p50={:?} p95={:?} max={:?}",
        samples[9], samples[18], samples[19]
    );
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}
