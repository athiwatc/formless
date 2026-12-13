use super::*;
use std::path::PathBuf;

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "formless-daemon-storage-full-{}",
            uuid::Uuid::new_v4()
        ));
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_full_run_teardown_stays_gated_until_probe_succeeds() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = TestDirectory::new();
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let db_file = paths.db_file();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let (session_id, run_id) = daemon
        .with_store(|store| {
            let session = store.create_session(None)?;
            let run_id = store.create_run(&session.id)?;
            Ok((session.id, run_id))
        })
        .unwrap();
    let page_count = daemon
        .with_store(|store| store.limit_to_current_page_count_for_test())
        .unwrap();

    let (tx, mut events) = mpsc::channel(32);
    daemon.subs.locked().push(Subscriber {
        conn: 1,
        tx: tx.into(),
        filter: Arc::new(StdMutex::new(EventFilter::default())),
        kick: CancellationToken::new(),
        gaps: BTreeMap::new(),
    });
    let (steer_tx, steer_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    daemon.runs.locked().insert(
        session_id.clone(),
        RunCtl {
            run_id: run_id.clone(),
            cancel: cancel.clone(),
            cancel_flag: cancel_flag.clone(),
            steer_tx,
            steering: Arc::new(Default::default()),
            retry: Arc::new(provider_retry_daemon::ProviderRetry::default()),
        },
    );
    let code = "x".repeat(1024 * 1024);
    *daemon.run_step_test.locked() = Some(Box::new(move |daemon| {
        daemon.with_store(|store| {
            store.create_tool_version(
                "storage-full-run-test",
                "test",
                "{}",
                "{}",
                &code,
                &formless_runtime::Capabilities::default(),
                256,
                "builtin",
            )?;
            Ok(())
        })
    }));

    daemon
        .clone()
        .run_loop_inner(
            session_id.clone(),
            run_id.clone(),
            cancel.clone(),
            cancel_flag.clone(),
            steer_rx,
        )
        .await;

    assert!(cancel.is_cancelled());
    assert!(cancel_flag.load(Ordering::SeqCst));
    assert!(daemon.runs.locked().is_empty());
    let state = daemon.storage_full.locked().clone().unwrap();
    assert!(state.affected_runs.contains_key(&run_id));
    let mut saw_pause = false;
    while let Ok(message) = events.try_recv() {
        if matches!(
            message,
            ServerMessage::Event(Event::RunPaused {
                session_id: event_session,
                run_id: event_run,
                error,
                ..
            }) if event_session == session_id
                && event_run == run_id
                && error.contains("disk full")
        ) {
            saw_pause = true;
            break;
        }
    }
    assert!(saw_pause);

    let probe_error = daemon.ensure_storage_available().unwrap_err();
    assert!(crate::storage::is_storage_full_error(&probe_error));
    assert!(daemon.storage_full.locked().is_some());
    let admission_error = daemon
        .start_run_forecast(session_id.clone(), None)
        .unwrap_err();
    assert!(crate::storage::is_storage_full_error(&admission_error));
    assert!(daemon.storage_full.locked().is_some());

    daemon
        .with_store(|store| store.set_max_page_count_for_test(page_count + 32))
        .unwrap();
    daemon.ensure_storage_available().unwrap();
    assert!(daemon.storage_full.locked().is_none());
    drop(daemon);

    let reopened = Store::open(&db_file).unwrap();
    let status = reopened.run_status(&run_id).unwrap();
    let error = reopened.run_error(&run_id).unwrap();
    assert_eq!(status.as_deref(), Some("paused"));
    assert_eq!(
        error.as_deref(),
        Some(crate::storage::StorageFullError.to_string().as_str())
    );
    let integrity_conn = rusqlite::Connection::open(&db_file).unwrap();
    let integrity: String = integrity_conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn terminal_status_write_failure_finishes_run_as_paused() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = TestDirectory::new();
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let db_file = paths.db_file();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let (session_id, run_id) = daemon
        .with_store(|store| {
            let session = store.create_session(None)?;
            let run_id = store.create_run(&session.id)?;
            Ok((session.id, run_id))
        })
        .unwrap();
    let page_count = daemon
        .with_store(|store| store.fail_run_status_update_with_full_pages_for_test(&run_id))
        .unwrap();

    let (tx, mut events) = mpsc::channel(32);
    daemon.subs.locked().push(Subscriber {
        conn: 1,
        tx: tx.into(),
        filter: Arc::new(StdMutex::new(EventFilter::default())),
        kick: CancellationToken::new(),
        gaps: BTreeMap::new(),
    });
    let (steer_tx, steer_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    daemon.runs.locked().insert(
        session_id.clone(),
        RunCtl {
            run_id: run_id.clone(),
            cancel: cancel.clone(),
            cancel_flag: cancel_flag.clone(),
            steer_tx,
            steering: Arc::new(Default::default()),
            retry: Arc::new(provider_retry_daemon::ProviderRetry::default()),
        },
    );
    *daemon.run_step_test.locked() = Some(Box::new(|_| Ok(())));

    daemon
        .clone()
        .run_loop_inner(
            session_id.clone(),
            run_id.clone(),
            cancel,
            cancel_flag,
            steer_rx,
        )
        .await;

    let mut finished_status = None;
    while let Ok(message) = events.try_recv() {
        if let ServerMessage::Event(Event::RunFinished {
            session_id: event_session,
            run_id: event_run,
            status,
        }) = message
        {
            if event_session == session_id && event_run == run_id {
                finished_status = Some(status);
            }
        }
    }
    assert_eq!(finished_status.as_deref(), Some("paused"));
    assert!(daemon
        .storage_full
        .locked()
        .as_ref()
        .is_some_and(|state| state.affected_runs.contains_key(&run_id)));
    daemon
        .with_store(|store| store.restore_run_status_update_after_full_pages_for_test(page_count))
        .unwrap();
    daemon.ensure_storage_available().unwrap();
    drop(daemon);

    let reopened = Store::open(&db_file).unwrap();
    assert_eq!(
        reopened.run_status(&run_id).unwrap().as_deref(),
        Some("paused")
    );
    let expected_reason = crate::storage::StorageFullError.to_string();
    assert_eq!(
        reopened.run_error(&run_id).unwrap().as_deref(),
        Some(expected_reason.as_str())
    );
    let integrity_conn = rusqlite::Connection::open(&db_file).unwrap();
    let integrity: String = integrity_conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn storage_full_after_terminal_write_persists_paused_and_remains_resumable() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = TestDirectory::new();
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let reopen_paths = paths.clone();
    let db_file = paths.db_file();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let (session_id, run_id) = daemon
        .with_store(|store| {
            let session = store.create_session(None)?;
            store.append_message(&session.id, "user", "resume this run")?;
            let run_id = store.create_run(&session.id)?;
            Ok((session.id, run_id))
        })
        .unwrap();

    let (tx, mut events) = mpsc::channel(32);
    daemon.subs.locked().push(Subscriber {
        conn: 1,
        tx: tx.into(),
        filter: Arc::new(StdMutex::new(EventFilter::default())),
        kick: CancellationToken::new(),
        gaps: BTreeMap::new(),
    });
    let (steer_tx, steer_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    daemon.runs.locked().insert(
        session_id.clone(),
        RunCtl {
            run_id: run_id.clone(),
            cancel: cancel.clone(),
            cancel_flag: cancel_flag.clone(),
            steer_tx,
            steering: Arc::new(Default::default()),
            retry: Arc::new(provider_retry_daemon::ProviderRetry::default()),
        },
    );
    *daemon.run_step_test.locked() = Some(Box::new(|_| Ok(())));

    let weak = Arc::downgrade(&daemon);
    let session_for_hook = session_id.clone();
    let run_for_hook = run_id.clone();
    let terminal_write_observed = Arc::new(AtomicBool::new(false));
    let observed = terminal_write_observed.clone();
    let status_page_count = Arc::new(StdMutex::new(None));
    let saved_page_count = status_page_count.clone();
    *daemon.run_terminal_status_recorded_test.locked() = Some(Arc::new(move || {
        let daemon = weak.upgrade().unwrap();
        assert_eq!(
            daemon
                .with_reader(|store| store.run_status(&run_for_hook))
                .unwrap()
                .as_deref(),
            Some("completed")
        );
        let page_count = daemon
            .with_store(|store| {
                store.fail_run_status_update_with_full_pages_for_test(&run_for_hook)
            })
            .unwrap();
        *saved_page_count
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(page_count);
        daemon.remember_storage_full(
            &anyhow::Error::new(crate::storage::StorageFullError),
            Some((&session_for_hook, &run_for_hook)),
        );
        observed.store(true, Ordering::SeqCst);
    }));

    daemon
        .clone()
        .run_loop_inner(
            session_id.clone(),
            run_id.clone(),
            cancel,
            cancel_flag,
            steer_rx,
        )
        .await;

    assert!(terminal_write_observed.load(Ordering::SeqCst));
    let page_count = status_page_count
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .unwrap();
    assert!(daemon
        .storage_full
        .locked()
        .as_ref()
        .is_some_and(|state| state.terminal_pause_runs.contains(&run_id)));
    assert_eq!(
        daemon
            .with_reader(|store| store.run_status(&run_id))
            .unwrap()
            .as_deref(),
        Some("completed"),
        "the corrective paused write is intentionally forced to fail"
    );
    let mut finished_status = None;
    while let Ok(message) = events.try_recv() {
        if let ServerMessage::Event(Event::RunFinished {
            session_id: event_session,
            run_id: event_run,
            status,
        }) = message
        {
            if event_session == session_id && event_run == run_id {
                finished_status = Some(status);
            }
        }
    }
    assert_eq!(finished_status.as_deref(), Some("paused"));

    let probe_error = daemon.ensure_storage_available().unwrap_err();
    assert!(crate::storage::is_storage_full_error(&probe_error));
    assert!(daemon.storage_full.locked().is_some());
    daemon
        .with_store(|store| store.restore_run_status_update_after_full_pages_for_test(page_count))
        .unwrap();
    assert!(daemon.ensure_storage_available().unwrap());
    assert!(daemon.storage_full.locked().is_none());
    drop(daemon);

    let reopened = Store::open(&db_file).unwrap();
    assert_eq!(
        reopened.run_status(&run_id).unwrap().as_deref(),
        Some("paused")
    );
    let expected_reason = crate::storage::StorageFullError.to_string();
    assert_eq!(
        reopened.run_error(&run_id).unwrap().as_deref(),
        Some(expected_reason.as_str())
    );
    let integrity_conn = rusqlite::Connection::open(&db_file).unwrap();
    let integrity: String = integrity_conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    drop(integrity_conn);
    drop(reopened);

    let resumed_daemon = Arc::new(Daemon::new(reopen_paths).unwrap());
    let (tx, mut resumed_events) = mpsc::channel(32);
    resumed_daemon.subs.locked().push(Subscriber {
        conn: 2,
        tx: tx.into(),
        filter: Arc::new(StdMutex::new(EventFilter::default())),
        kick: CancellationToken::new(),
        gaps: BTreeMap::new(),
    });
    *resumed_daemon.run_step_test.locked() = Some(Box::new(|_| Ok(())));
    assert_eq!(
        resumed_daemon
            .handle(Request::ResumeRun {
                session_id: session_id.clone(),
            })
            .await
            .unwrap(),
        json!({"started":true})
    );
    let resumed_run = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let ServerMessage::Event(Event::RunFinished {
                session_id: event_session,
                run_id: event_run,
                status,
            }) = resumed_events.recv().await.unwrap()
            {
                if event_session == session_id {
                    assert_ne!(event_run, run_id);
                    assert_eq!(status, "completed");
                    break event_run;
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        resumed_daemon
            .with_reader(|store| store.run_status(&resumed_run))
            .unwrap()
            .as_deref(),
        Some("completed")
    );
}

#[tokio::test]
async fn storage_recovery_preserves_abandoned_and_completed_runs() {
    let root = TestDirectory::new();
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let (abandoned_session, abandoned_run, completed_session, completed_run) = daemon
        .with_store(|store| {
            let abandoned_session = store.create_session(None)?;
            let abandoned_run = store.create_run(&abandoned_session.id)?;
            store.set_run_status(&abandoned_run, "paused")?;
            let completed_session = store.create_session(None)?;
            let completed_run = store.create_run(&completed_session.id)?;
            store.set_run_error(&completed_run, "completed normally")?;
            store.set_run_status(&completed_run, "completed")?;
            Ok((
                abandoned_session.id,
                abandoned_run,
                completed_session.id,
                completed_run,
            ))
        })
        .unwrap();
    let storage_error = anyhow::Error::new(crate::storage::StorageFullError);
    daemon.remember_storage_full(&storage_error, Some((&abandoned_session, &abandoned_run)));
    let abandoned = daemon
        .handle(Request::AbandonRun {
            session_id: abandoned_session.clone(),
        })
        .await
        .unwrap();
    assert_eq!(abandoned["abandoned"], true);
    daemon.latch_storage_full_error(storage_error, Some((&completed_session, &completed_run)));

    daemon.ensure_storage_available().unwrap();
    let (abandoned_status, completed_status, completed_error) = daemon
        .with_reader(|store| {
            Ok((
                store.run_status(&abandoned_run)?,
                store.run_status(&completed_run)?,
                store.run_error(&completed_run)?,
            ))
        })
        .unwrap();
    assert_eq!(abandoned_status.as_deref(), Some("abandoned"));
    assert_eq!(completed_status.as_deref(), Some("completed"));
    assert_eq!(completed_error.as_deref(), Some("completed normally"));
}

#[test]
fn successful_storage_probe_cannot_clear_a_replacement_outage() {
    let root = TestDirectory::new();
    std::fs::create_dir_all(root.0.join("artifacts")).unwrap();
    let store = Store::open(&root.0.join("formless.db")).unwrap();
    let mut live = Some(StorageFullState {
        generation: 1,
        ..Default::default()
    });
    // Two callers probe the same outage successfully. Only one finishes
    // before a new failure arrives, also at generation 1.
    let slow = live.clone().unwrap();
    let fast = live.clone().unwrap();
    store.probe_write().unwrap();
    store.probe_write().unwrap();
    assert!(fast.clear_after_probe(&mut live));
    assert!(live.is_none());
    let replacement = StorageFullState {
        generation: 1,
        affected_runs: HashMap::from([("run".into(), "session".into())]),
        terminal_pause_runs: HashSet::from(["run".into()]),
        ..Default::default()
    };
    live = Some(replacement.clone());
    assert!(!slow.clear_after_probe(&mut live));
    let state = live.as_mut().unwrap();
    assert_eq!(state.affected_runs["run"], "session");
    assert!(state.terminal_pause_runs.contains("run"));

    // A newer generation within the same outage must also be retained.
    state.generation += 1;
    assert!(!replacement.clear_after_probe(&mut live));
    let fresh = live.clone().unwrap();
    store.probe_write().unwrap();
    assert!(fresh.clear_after_probe(&mut live));
    assert!(live.is_none());
}

#[test]
fn storage_recovery_waits_for_artifact_filesystem_probe() {
    let root = TestDirectory::new();
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let artifact_dir = paths.data_dir.join("artifacts");
    let moved_artifact_dir = paths.data_dir.join("artifacts-saved");
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let storage_error = anyhow::Error::new(crate::storage::StorageFullError);
    daemon.remember_storage_full(&storage_error, None);

    std::fs::rename(&artifact_dir, &moved_artifact_dir).unwrap();
    std::fs::write(&artifact_dir, b"not a directory").unwrap();
    let error = daemon.ensure_storage_available().unwrap_err();
    assert!(crate::storage::is_storage_full_error(&error));
    assert!(daemon.storage_full.locked().is_some());
    std::fs::remove_file(&artifact_dir).unwrap();
    std::fs::rename(&moved_artifact_dir, &artifact_dir).unwrap();

    assert!(daemon.ensure_storage_available().unwrap());
    assert!(daemon.storage_full.locked().is_none());
}

#[cfg(unix)]
#[test]
fn artifact_io_storage_full_error_latches_the_active_run() {
    let root = TestDirectory::new();
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let (session_id, run_id) = daemon
        .with_store(|store| {
            let session = store.create_session(None)?;
            let run_id = store.create_run(&session.id)?;
            Ok((session.id, run_id))
        })
        .unwrap();
    let cancel = CancellationToken::new();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let (steer_tx, _) = mpsc::unbounded_channel();
    daemon.runs.locked().insert(
        session_id.clone(),
        RunCtl {
            run_id: run_id.clone(),
            cancel: cancel.clone(),
            cancel_flag: cancel_flag.clone(),
            steer_tx,
            steering: Arc::new(Default::default()),
            retry: Arc::new(provider_retry_daemon::ProviderRetry::default()),
        },
    );

    let error = daemon.latch_storage_full_error(
        std::io::Error::from_raw_os_error(libc::ENOSPC).into(),
        Some((&session_id, &run_id)),
    );
    assert!(crate::storage::is_storage_full_error(&error));
    assert!(cancel.is_cancelled());
    assert!(cancel_flag.load(Ordering::SeqCst));
    assert!(daemon
        .storage_full
        .locked()
        .as_ref()
        .is_some_and(|state| state.affected_runs.contains_key(&run_id)));
}

#[test]
fn run_registration_cannot_cross_storage_outage_publication() {
    let root = TestDirectory::new();
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let (active, waiting, run_id) = daemon
        .with_store(|store| {
            let active = store.create_session(None)?;
            let waiting = store.create_session(None)?;
            let run_id = store.create_run(&active.id)?;
            Ok((active.id, waiting.id, run_id))
        })
        .unwrap();
    let cancel = CancellationToken::new();
    let (steer_tx, _) = mpsc::unbounded_channel();
    daemon.runs.locked().insert(
        active,
        RunCtl {
            run_id: run_id.clone(),
            cancel: cancel.clone(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            steer_tx,
            steering: Arc::new(Default::default()),
            retry: Arc::new(provider_retry_daemon::ProviderRetry::default()),
        },
    );

    let reached = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    *daemon.storage_full_before_publish_test.locked() = Some(Arc::new({
        let reached = reached.clone();
        let resume = resume.clone();
        move || {
            reached.wait();
            resume.wait();
        }
    }));
    let registration_blocked = std::thread::scope(|scope| {
        let outage = scope.spawn(|| {
            daemon.remember_storage_full(&daemon.storage_full_error(), None);
        });
        reached.wait();
        let blocked = matches!(
            daemon.runs.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        resume.wait();
        outage.join().unwrap();
        blocked
    });

    assert!(
        registration_blocked,
        "run registration was open before outage publication"
    );
    assert!(cancel.is_cancelled());
    assert!(daemon.storage_full_run_notified(&run_id));
    let error = daemon.start_run_forecast(waiting, None).unwrap_err();
    assert!(crate::storage::is_storage_full_error(&error));
}

#[tokio::test]
async fn storage_full_comparison_refuses_batch_without_forks() {
    let root = TestDirectory::new();
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let (session, active, run_id) = daemon
        .with_store(|store| {
            let session = store.create_session(None)?;
            let active = store.create_session(None)?;
            let run_id = store.create_run(&active.id)?;
            Ok((session.id, active.id, run_id))
        })
        .unwrap();
    let (control, _steer_rx) = RunCtl::reserve(run_id);
    daemon.runs.locked().insert(active, control);
    daemon.remember_storage_full(&daemon.storage_full_error(), None);
    let before = daemon.with_reader(|store| store.list_sessions()).unwrap();

    let error = daemon
        .compare_models(
            &session,
            vec!["alpha".into(), "beta".into()],
            Some("compare".into()),
            false,
        )
        .await
        .unwrap_err();

    assert!(crate::storage::is_storage_full_error(&error), "{error:#}");
    assert_eq!(
        daemon.with_reader(|store| store.list_sessions()).unwrap(),
        before
    );
    assert_eq!(daemon.runs.locked().len(), 1);
}
