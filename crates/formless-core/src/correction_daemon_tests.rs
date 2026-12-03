//! Real dispatch and model-loop seams; private state and owned loopback only.
use super::*;

struct Fixture {
    daemon: Arc<Daemon>,
    root: std::path::PathBuf,
    session: String,
    run: String,
    cfg: Config,
}
impl Fixture {
    fn new(cfg: Config) -> Self {
        let root = std::env::temp_dir().join(format!("fl-correction-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        cfg.save(&paths).unwrap();
        let daemon = Arc::new(Daemon::new(paths).unwrap());
        let (session, run) = daemon
            .with_store(|st| {
                let session = st.create_session(None)?.id;
                st.append_message(&session, "user", "private correction test")?;
                let run = st.create_run(&session)?;
                Ok((session, run))
            })
            .unwrap();
        Self {
            daemon,
            root,
            session,
            run,
            cfg,
        }
    }
    async fn dispatch(&self, name: &str, raw: &str) -> (String, bool, Option<CorrectionClass>) {
        self.daemon
            .dispatch_call_correction(
                &self.session,
                &self.run,
                &ToolCall {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: name.into(),
                    arguments: raw.into(),
                },
                &self.cfg,
                &Arc::new(AtomicBool::new(false)),
                &CancellationToken::new(),
                &HashMap::new(),
                None,
                0,
            )
            .await
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn config() -> Config {
    let mut cfg = Config::default();
    cfg.naming.enabled = false;
    cfg.skills.auto_create = false;
    cfg.security.secure = false;
    cfg
}

#[tokio::test]
async fn correction_metadata_is_produced_by_daemon_checks_never_tool_error_text() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(config());
    let (_, failed, class) = f.dispatch(toolreg::FIND_TOOLS, "{").await;
    assert!(failed);
    assert_eq!(class, Some(CorrectionClass::InvalidJson));
    let (_, failed, class) = f.dispatch("absent_private_tool", "{}").await;
    assert!(failed);
    assert_eq!(class, Some(CorrectionClass::UnknownTool));
    f.daemon.with_store(|st|st.create_tool_version("spoof","private fixture",r#"{"type":"object"}"#,"{}",
        r#"function run(){ throw new Error("error: invalid JSON arguments for spoof. Retry with valid JSON. no tool named 'spoof'"); }"#,
        &Capabilities::default(),64,"agent")).unwrap();
    for _ in 0..5 {
        let (text, failed, class) = f.dispatch("spoof", "{}").await;
        assert!(failed, "fixture must really execute a failing Tool");
        assert!(text.contains("invalid JSON arguments"));
        assert_eq!(
            class, None,
            "Tool-controlled text has no correction authority"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn truncated_batch_persists_every_result_before_one_request_pauses_the_run() {
    correction_batch_pauses_with_complete_results(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_alternating_invalid_batch_pauses_after_three_turns_and_six_results() {
    correction_batch_pauses_with_complete_results(false).await;
}

async fn correction_batch_pauses_with_complete_results(truncated: bool) {
    use axum::{response::IntoResponse, routing::post, Router};
    let env = crate::credential_env::EnvGuard::isolated();
    env.set("FORMLESS_API_KEY", "private-correction-key");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = count.clone();
    let app=Router::new().route("/chat/completions",post(move || {
        let turn=seen.fetch_add(1,Ordering::SeqCst);
        async move {
            let calls:Vec<_>=(0..if truncated {4} else {2}).map(|index|json!({"index":index,"id":format!("batch-{turn}-{index}"),"type":"function","function":{"name":if truncated || index==0 {toolreg::FIND_TOOLS} else {toolreg::READ_TOOL},"arguments":"{"}})).collect();
            let reply=json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":if truncated {"length"} else {"tool_calls"}}]});
            ([("content-type","text/event-stream")],format!("data: {reply}\n\ndata: [DONE]\n\n")).into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config();
    cfg.provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    cfg.provider.model = "private-correction-model".into();
    cfg.provider
        .model_context_tokens
        .insert(cfg.provider.model.clone(), 100_000);
    cfg.provider.auto_test_models = false;
    cfg.provider.max_retries = 0;
    struct Server(tokio::task::JoinHandle<()>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _server = Server(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    }));
    let f = Fixture::new(cfg);
    let cancel = CancellationToken::new();
    let flag = Arc::new(AtomicBool::new(false));
    let (steer_tx, steer_rx) = mpsc::unbounded_channel();
    f.daemon.runs.locked().insert(
        f.session.clone(),
        RunCtl {
            run_id: f.run.clone(),
            cancel: cancel.clone(),
            cancel_flag: flag.clone(),
            steer_tx,
            steering: Arc::new(Default::default()),
            retry: Arc::default(),
        },
    );
    let (tx, mut events) = mpsc::channel(128);
    f.daemon.subs.locked().push(Subscriber {
        conn: 1,
        tx: tx.into(),
        filter: Arc::new(StdMutex::new(EventFilter::default())),
        kick: CancellationToken::new(),
        gaps: Default::default(),
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        f.daemon
            .clone()
            .run_loop_inner(f.session.clone(), f.run.clone(), cancel, flag, steer_rx),
    )
    .await
    .unwrap();
    assert_eq!(
        count.load(Ordering::SeqCst),
        if truncated {1} else {3},
        "never dispatch another paid request after the third identical correction or all-correction turn"
    );
    assert_eq!(
        f.daemon
            .with_reader(|st| st.run_status(&f.run))
            .unwrap()
            .as_deref(),
        Some("paused")
    );
    assert!(f
        .daemon
        .with_reader(|st| st.run_error(&f.run))
        .unwrap()
        .unwrap()
        .starts_with("stuck: repeated daemon correction:"));
    assert!(f.daemon.runs.locked().is_empty());
    let mut pause = false;
    let mut finished = false;
    while let Ok(message) = events.try_recv() {
        match message {
            ServerMessage::Event(Event::RunPaused {
                explained: Some(explained),
                ..
            }) => {
                assert_eq!(explained.category, "stuck");
                assert!(explained.action.unwrap().contains("Resume"));
                pause = true;
            }
            ServerMessage::Event(Event::RunFinished { status, .. }) => {
                assert_eq!(status, "paused");
                finished = true;
            }
            _ => {}
        }
    }
    assert!(
        pause && finished,
        "attached clients must see the explained pause and terminal status"
    );
    let transcript = f
        .daemon
        .with_reader(|st| st.list_messages(&f.session))
        .unwrap();
    let calls: Vec<Value> = transcript
        .iter()
        .filter(|m| m.role == "assistant")
        .flat_map(|message| {
            let meta: Value = serde_json::from_str(message.meta.as_deref().unwrap()).unwrap();
            meta["tool_calls"].as_array().unwrap().clone()
        })
        .collect();
    let expected_pairs = if truncated { 4 } else { 6 };
    assert_eq!(calls.len(), expected_pairs);
    let results: Vec<Value> = transcript
        .iter()
        .filter(|m| m.role == "tool")
        .map(|m| serde_json::from_str(m.meta.as_deref().unwrap()).unwrap())
        .collect();
    assert_eq!(
        results.len(),
        expected_pairs,
        "even calls after the third correction need results for Resume"
    );
    for call in &calls {
        assert_eq!(
            results
                .iter()
                .filter(|result| result["tool_call_id"] == call["id"] && result["is_error"] == true)
                .count(),
            1
        );
    }
    assert!(
        f.daemon
            .with_reader(|st| st.builtin_stats(None))
            .unwrap()
            .is_empty(),
        "daemon corrections must never execute built-ins"
    );
}

#[tokio::test]
async fn script_children_keep_step_tokens_under_low_wrapper_retention() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let mut cfg = config();
    cfg.metrics.retention_per_tool = 1;
    let f = Fixture::new(cfg);
    let (tool_a, tool_b) = f
        .daemon
        .with_store(|st| {
            let schema = r#"{"type":"object","properties":{"n":{"type":"integer"}}}"#;
            let a = st
                .create_tool_version(
                    "retention_a",
                    "test",
                    schema,
                    "{}",
                    "function run(i){return i.n;}",
                    &Capabilities::default(),
                    64,
                    "agent",
                )?
                .0
                .id;
            let b = st
                .create_tool_version(
                    "retention_b",
                    "test",
                    schema,
                    "{}",
                    "function run(i){return i.n;}",
                    &Capabilities::default(),
                    64,
                    "agent",
                )?
                .0
                .id;
            Ok((a, b))
        })
        .unwrap();
    let (other_run, other_wrapper) = f
        .daemon
        .with_store(|st| {
            let run = st.create_run(&f.session)?;
            let wrapper = uuid::Uuid::new_v4().to_string();
            st.start_run_script_invocation(&wrapper, &f.session, &run, None, "{}")?;
            st.finish_run_script_invocation(&wrapper, "success", "", "", 0, 1)?;
            Ok((run, wrapper))
        })
        .unwrap();
    let since = chrono::Utc::now().to_rfc3339();
    for name in ["retention_a", "retention_b"] {
        let args = json!({"code": format!("return await tools.{name}({{n: 1}});"), "uses": [name]});
        let (text, failed, _) = f.dispatch(toolreg::RUN_SCRIPT, &args.to_string()).await;
        assert!(!failed, "{text}");
    }
    f.daemon
        .with_store(|st| {
            st.record_usage(
                &f.session,
                &f.run,
                "m",
                &crate::provider::Usage {
                    prompt_tokens: 100,
                    ..Default::default()
                },
            )?;
            st.attribute_step_tokens(&f.run, &since, 100, 2, 1)
        })
        .unwrap();
    let paths = Paths::from_dirs(f.root.join("data"), f.root.join("config")).unwrap();
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let tokens = |tool_id: &str| {
        db.query_row(
            "SELECT tokens FROM invocations WHERE tool_id=?1 AND run_id=?2",
            rusqlite::params![tool_id, f.run],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(tokens(&tool_a), 50);
    assert_eq!(tokens(&tool_b), 50);
    let wrappers_for_run: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM invocations WHERE tool_id='builtin:run_script' AND run_id=?1",
            [&f.run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(wrappers_for_run, 1);
    let other_wrapper_exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE id=?1 AND run_id=?2)",
            rusqlite::params![other_wrapper, other_run],
            |row| row.get(0),
        )
        .unwrap();
    assert!(other_wrapper_exists);
}

#[test]
fn attributed_wrappers_are_pruned_across_terminal_runs() {
    let f = Fixture::new(config());
    let record_wrapper = |run_id: &str, since: &str| {
        let wrapper = uuid::Uuid::new_v4().to_string();
        f.daemon
            .with_store(|st| {
                st.start_run_script_invocation(&wrapper, &f.session, run_id, None, "{}")?;
                st.finish_run_script_invocation(&wrapper, "success", "", "", 0, 1)?;
                st.attribute_step_tokens(run_id, since, 0, 1, 1)
            })
            .unwrap();
        wrapper
    };

    for status in ["interrupted", "resumed", "abandoned"] {
        let run = f.daemon.with_store(|st| st.create_run(&f.session)).unwrap();
        let since = chrono::Utc::now().to_rfc3339();
        record_wrapper(&run, &since);
        f.daemon
            .with_store(|st| st.set_run_status(&run, status))
            .unwrap();
    }
    let paths = Paths::from_dirs(f.root.join("data"), f.root.join("config")).unwrap();
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let wrapper_count = || {
        db.query_row(
            "SELECT COUNT(*) FROM invocations WHERE tool_id='builtin:run_script'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(wrapper_count(), 1);

    let interrupted = f.daemon.with_store(|st| st.create_run(&f.session)).unwrap();
    let since = chrono::Utc::now().to_rfc3339();
    let un_attributed_wrapper = uuid::Uuid::new_v4().to_string();
    f.daemon
        .with_store(|st| {
            st.start_run_script_invocation(
                &un_attributed_wrapper,
                &f.session,
                &interrupted,
                None,
                "{}",
            )?;
            st.finish_run_script_invocation(&un_attributed_wrapper, "success", "", "", 0, 1)?;
            st.set_run_status(&interrupted, "interrupted")
        })
        .unwrap();

    let latest = f.daemon.with_store(|st| st.create_run(&f.session)).unwrap();
    let latest_since = chrono::Utc::now().to_rfc3339();
    record_wrapper(&latest, &latest_since);
    let pending_exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE id=?1)",
            [&un_attributed_wrapper],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pending_exists);
    assert_eq!(wrapper_count(), 2);

    f.daemon
        .with_store(|st| st.attribute_step_tokens(&interrupted, &since, 0, 1, 1))
        .unwrap();
    assert_eq!(wrapper_count(), 1);
}

#[tokio::test]
async fn direct_run_script_retention_uses_runtime_completion_without_step_attribution() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let mut cfg = config();
    cfg.metrics.retention_per_tool = 1;
    let f = Fixture::new(cfg);

    for result in [1, 2] {
        let (text, ok) = f
            .daemon
            .call_tool_direct_outcome(
                &f.session,
                toolreg::RUN_SCRIPT,
                json!({"code": format!("return {result};"), "uses": []}),
            )
            .await;
        assert!(ok, "{text}");
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap()["result"],
            json!(result)
        );
    }

    let paths = Paths::from_dirs(f.root.join("data"), f.root.join("config")).unwrap();
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let (count, attributed): (i64, i64) = db
        .query_row(
            "SELECT COUNT(*),COALESCE(SUM(script_step_attributed),0)
             FROM invocations WHERE tool_id='builtin:run_script' AND run_id='direct'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(attributed, 1);
}

#[test]
fn unrelated_invocation_finish_does_not_apply_its_retention_to_script_wrappers() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let mut cfg = config();
    cfg.metrics.retention_per_tool = 5;
    let f = Fixture::new(cfg);
    let since = chrono::Utc::now().to_rfc3339();
    for _ in 0..2 {
        let wrapper = uuid::Uuid::new_v4().to_string();
        f.daemon
            .with_store(|st| {
                st.start_run_script_invocation(&wrapper, &f.session, &f.run, None, "{}")?;
                st.finish_run_script_invocation(&wrapper, "success", "", "", 0, 5)
            })
            .unwrap();
    }
    f.daemon
        .with_store(|st| st.attribute_step_tokens(&f.run, &since, 100, 1, 5))
        .unwrap();
    let paths = Paths::from_dirs(f.root.join("data"), f.root.join("config")).unwrap();
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let attributed: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM invocations
             WHERE tool_id='builtin:run_script' AND run_id=?1 AND script_step_attributed=1",
            [&f.run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attributed, 2);
    drop(db);
    let other_tool_id = f
        .daemon
        .with_store(|st| {
            st.create_tool_version(
                "retention_unrelated",
                "test",
                "{}",
                "{}",
                "function run(){return null;}",
                &Capabilities::default(),
                64,
                "agent",
            )
        })
        .unwrap()
        .0
        .id;
    let other_invocation = uuid::Uuid::new_v4().to_string();
    f.daemon
        .with_store(|st| {
            st.start_invocation_with_id(
                &other_invocation,
                &other_tool_id,
                1,
                Some(&f.session),
                Some(&f.run),
                None,
                "{}",
            )?;
            st.finish_invocation(
                &other_invocation,
                &other_tool_id,
                "success",
                "",
                "{}",
                "",
                1,
                1,
            )?;
            Ok(())
        })
        .unwrap();

    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let wrappers: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM invocations WHERE tool_id='builtin:run_script' AND run_id=?1",
            [&f.run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(wrappers, 2);
}

#[tokio::test]
async fn terminal_run_cleanup_prunes_unattributed_top_level_script_wrappers() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let mut cfg = config();
    cfg.metrics.retention_per_tool = 1;
    let f = Fixture::new(cfg);

    for _ in 0..2 {
        let wrapper = uuid::Uuid::new_v4().to_string();
        f.daemon
            .with_store(|st| {
                st.start_run_script_invocation(&wrapper, &f.session, &f.run, None, "{}")?;
                st.finish_run_script_invocation(&wrapper, "success", "", "", 0, 1)
            })
            .unwrap();
    }
    f.daemon
        .finish_run(f.session.clone(), f.run.clone(), "abandoned")
        .await;

    let paths = Paths::from_dirs(f.root.join("data"), f.root.join("config")).unwrap();
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let (count, attributed): (i64, i64) = db
        .query_row(
            "SELECT COUNT(*),COALESCE(SUM(script_step_attributed),0)
             FROM invocations WHERE tool_id='builtin:run_script' AND run_id=?1",
            [&f.run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(attributed, 1);
}

#[tokio::test]
async fn startup_recovery_prunes_finished_unattributed_script_wrappers() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-wrapper-recovery-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut cfg = config();
    cfg.metrics.retention_per_tool = 1;
    cfg.save(&paths).unwrap();
    {
        let store = Store::open(&paths.db_file()).unwrap();
        let session = store.create_session(None).unwrap().id;
        let run = store.create_run(&session).unwrap();
        for _ in 0..2 {
            let wrapper = uuid::Uuid::new_v4().to_string();
            store
                .start_run_script_invocation(&wrapper, &session, &run, None, "{}")
                .unwrap();
            store
                .finish_run_script_invocation(&wrapper, "success", "", "", 0, 1)
                .unwrap();
        }
    }

    let daemon = Daemon::new(paths.clone()).unwrap();
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let (count, attributed): (i64, i64) = db
        .query_row(
            "SELECT COUNT(*),COALESCE(SUM(script_step_attributed),0)
             FROM invocations WHERE tool_id='builtin:run_script'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(attributed, 1);
    drop(db);
    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn wrapper_cleanup_skips_pruning_when_config_cannot_be_loaded() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root =
        std::env::temp_dir().join(format!("fl-wrapper-config-error-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut cfg = config();
    cfg.metrics.retention_per_tool = 500;
    cfg.save(&paths).unwrap();
    let (session, run) = {
        let store = Store::open(&paths.db_file()).unwrap();
        let session = store.create_session(None).unwrap().id;
        let run = store.create_run(&session).unwrap();
        let since = chrono::Utc::now().to_rfc3339();
        for _ in 0..201 {
            let wrapper = uuid::Uuid::new_v4().to_string();
            store
                .start_run_script_invocation(&wrapper, &session, &run, None, "{}")
                .unwrap();
            store
                .finish_run_script_invocation(&wrapper, "success", "", "", 0, 500)
                .unwrap();
        }
        store
            .attribute_step_tokens(&run, &since, 201, 1, 500)
            .unwrap();
        (session, run)
    };
    std::fs::write(paths.config_file(), "metrics = [").unwrap();

    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let wrapper_count = || {
        db.query_row(
            "SELECT COUNT(*) FROM invocations WHERE tool_id='builtin:run_script' AND run_id=?1",
            [&run],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(
        wrapper_count(),
        201,
        "startup must not guess a retention cap"
    );
    daemon
        .finish_run(session.clone(), run.clone(), "abandoned")
        .await;
    assert_eq!(
        wrapper_count(),
        201,
        "Run cleanup must skip pruning without config"
    );

    drop(db);
    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread")]
async fn subagent_script_wrapper_gets_the_main_step_share() {
    use axum::{response::IntoResponse, routing::post, Json, Router};
    let env = crate::credential_env::EnvGuard::isolated();
    env.set("FORMLESS_API_KEY", "private-subagent-script-key");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = count.clone();
    let script_args = json!({"code":"return 1;","uses":[]}).to_string();
    let app = Router::new().route("/chat/completions", post(move |Json(_): Json<Value>| {
        let index = seen.fetch_add(1, Ordering::SeqCst);
        let script_args = script_args.clone();
        async move {
            let reply = if index == 0 {
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"sub-script-call","type":"function","function":{"name":"run_script","arguments":script_args}}]},"finish_reason":"tool_calls"}]})
            } else {
                json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]})
            };
            ([ ("content-type", "text/event-stream") ], format!("data: {reply}\n\ndata: [DONE]\n\n")).into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config();
    cfg.provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    cfg.provider.model = "private-subagent-script-model".into();
    cfg.provider.auto_test_models = false;
    cfg.provider.max_retries = 0;
    cfg.provider
        .model_context_tokens
        .insert(cfg.provider.model.clone(), 100_000);
    cfg.roles
        .insert("worker".into(), crate::config::RoleCfg::default());
    struct Server(tokio::task::JoinHandle<()>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _server = Server(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    }));
    let f = Fixture::new(cfg);
    let parent_tool = f
        .daemon
        .with_store(|st| {
            st.create_tool_version(
                "subagent_parent",
                "test",
                r#"{"type":"object"}"#,
                "{}",
                "function run(){return 1;}",
                &Capabilities::default(),
                64,
                "agent",
            )
        })
        .unwrap()
        .0;
    let since = chrono::Utc::now().to_rfc3339();
    let parent_id = f
        .daemon
        .with_store(|st| {
            st.start_invocation(
                &parent_tool.id,
                1,
                Some(&f.session),
                Some(&f.run),
                None,
                "{}",
            )
        })
        .unwrap();
    let flag = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let answer = f
        .daemon
        .run_subagent_text(
            &f.session,
            &f.run,
            "subagent_parent",
            "run one script",
            None,
            Some("role:worker"),
            &f.cfg,
            &flag,
            &cancel,
            1,
            Some(&parent_id),
        )
        .await
        .unwrap();
    assert_eq!(answer, "finished");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    f.daemon
        .with_store(|st| {
            st.record_usage(
                &f.session,
                &f.run,
                "m",
                &crate::provider::Usage {
                    prompt_tokens: 100,
                    ..Default::default()
                },
            )?;
            st.attribute_step_tokens(&f.run, &since, 100, 1, f.cfg.metrics.retention_per_tool)
        })
        .unwrap();
    let paths = Paths::from_dirs(f.root.join("data"), f.root.join("config")).unwrap();
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let parent_tokens: i64 = db
        .query_row(
            "SELECT tokens FROM invocations WHERE id=?1",
            [&parent_id],
            |row| row.get(0),
        )
        .unwrap();
    let (script_parent, script_tokens): (Option<String>, i64) = db.query_row(
        "SELECT i.parent_id,i.tokens FROM invocations i JOIN scripts s ON s.id=i.id WHERE i.run_id=?1",
        [&f.run], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(script_parent.as_deref(), Some(parent_id.as_str()));
    assert_eq!(parent_tokens, 100);
    assert_eq!(script_tokens, 0);
    let invocation_tokens: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(tokens),0) FROM invocations WHERE run_id=?1",
            [&f.run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(invocation_tokens, 100);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_subagent_script_wrapper_waits_for_parent_completion() {
    use axum::{response::IntoResponse, routing::post, Json, Router};

    let env = crate::credential_env::EnvGuard::isolated();
    env.set("FORMLESS_API_KEY", "private-background-script-key");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = requests.clone();
    let release_first = Arc::new(tokio::sync::Notify::new());
    let first_gate = release_first.clone();
    let second_started = Arc::new(tokio::sync::Notify::new());
    let second_signal = second_started.clone();
    let release_second = Arc::new(tokio::sync::Notify::new());
    let second_gate = release_second.clone();
    let script_args = json!({
        "code": "return await tools.background_child({n: 7});",
        "uses": ["background_child"]
    })
    .to_string();
    let app = Router::new().route(
        "/chat/completions",
        post(move |Json(_): Json<Value>| {
            let index = seen.fetch_add(1, Ordering::SeqCst);
            let script_args = script_args.clone();
            let first_gate = first_gate.clone();
            let second_signal = second_signal.clone();
            let second_gate = second_gate.clone();
            async move {
                let reply = if index == 0 {
                    first_gate.notified().await;
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"background-script-call","type":"function","function":{"name":"run_script","arguments":script_args}}]},"finish_reason":"tool_calls"}]})
                } else {
                    second_signal.notify_one();
                    second_gate.notified().await;
                    json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]})
                };
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {reply}\n\ndata: [DONE]\n\n"),
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config();
    cfg.provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    cfg.provider.model = "private-background-script-model".into();
    cfg.provider.auto_test_models = false;
    cfg.provider.max_retries = 0;
    cfg.provider
        .model_context_tokens
        .insert(cfg.provider.model.clone(), 100_000);
    cfg.roles
        .insert("worker".into(), crate::config::RoleCfg::default());
    cfg.tools.pending_threshold_secs = 0;
    cfg.metrics.retention_per_tool = 1;
    let f = Fixture::new(cfg);
    let child_tool_id = f
        .daemon
        .with_store(|st| {
            st.create_tool_version(
                "background_child",
                "test",
                r#"{"type":"object","properties":{"n":{"type":"integer"}}}"#,
                "{}",
                "function run(i){return i.n;}",
                &Capabilities::default(),
                64,
                "agent",
            )
        })
        .unwrap()
        .0
        .id;
    let parent_tool_id = f
        .daemon
        .with_store(|st| {
            st.create_tool_version(
                "background_parent",
                "test",
                r#"{"type":"object","properties":{"task":{"type":"string"}},"required":["task"]}"#,
                "{}",
                "function run(i){return agents.run(i.task,{role:'worker'});}",
                &Capabilities::parse(&["agent".to_string()]).unwrap(),
                64,
                "agent",
            )
        })
        .unwrap()
        .0
        .id;
    struct Server(tokio::task::JoinHandle<()>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _server = Server(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    }));

    let since = chrono::Utc::now().to_rfc3339();
    let (pending_text, failed, correction) = f
        .dispatch("background_parent", r#"{"task":"run a script"}"#)
        .await;
    assert!(!failed, "{pending_text}");
    assert_eq!(correction, None);
    let pending: Value = serde_json::from_str(&pending_text).unwrap();
    assert_eq!(pending["status"], "pending");
    let handle = pending["invocation_id"].as_str().unwrap().to_string();

    let paths = Paths::from_dirs(f.root.join("data"), f.root.join("config")).unwrap();
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let parent_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(id) = db.query_row(
                "SELECT id FROM invocations WHERE tool_id=?1 AND run_id=?2 ORDER BY rowid DESC LIMIT 1",
                rusqlite::params![parent_tool_id, f.run],
                |row| row.get::<_, String>(0),
            ) {
                break id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background Tool Invocation did not start");
    f.daemon
        .with_store(|st| {
            st.record_usage(
                &f.session,
                &f.run,
                "m",
                &crate::provider::Usage {
                    prompt_tokens: 100,
                    ..Default::default()
                },
            )?;
            st.attribute_step_tokens(&f.run, &since, 100, 1, 1)
        })
        .unwrap();
    release_first.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), second_started.notified())
        .await
        .expect("sub-agent did not reach its next model step");

    let (wrapper_id, marker, parent_status): (String, i64, String) = db
        .query_row(
            "SELECT wrapper.id,wrapper.script_step_attributed,parent.status
             FROM invocations wrapper JOIN invocations parent ON parent.id=wrapper.parent_id
             WHERE wrapper.tool_id='builtin:run_script' AND parent.id=?1",
            [&parent_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(marker, 0);
    assert_eq!(parent_status, "running");

    let (direct_text, direct_ok) = f
        .daemon
        .call_tool_direct_outcome(
            &f.session,
            toolreg::RUN_SCRIPT,
            json!({"code":"return 9;","uses":[]}),
        )
        .await;
    assert!(direct_ok, "{direct_text}");
    let still_waiting: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE id=?1 AND script_step_attributed=0)",
            [&wrapper_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        still_waiting,
        "nested wrapper must survive until its parent finishes"
    );
    release_second.notify_one();

    let (result, ok) = f
        .daemon
        .call_tool_direct_outcome(
            &f.session,
            toolreg::AWAIT_INVOCATION,
            json!({"invocation_id":handle}),
        )
        .await;
    assert!(ok, "{result}");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    let wrapper_remaining: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE id=?1)",
            [&wrapper_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !wrapper_remaining,
        "nested wrapper is pruned after parent completion"
    );
    let owned_child_count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM invocations WHERE tool_id=?1 AND run_id=?2",
            rusqlite::params![child_tool_id, f.run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owned_child_count, 1);
    let parent_tokens: i64 = db
        .query_row(
            "SELECT tokens FROM invocations WHERE id=?1",
            [&parent_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parent_tokens, 100);
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_model_loop_has_independent_correction_guard_and_complete_results() {
    use axum::{response::IntoResponse, routing::post, Router};
    let env = crate::credential_env::EnvGuard::isolated();
    env.set("FORMLESS_API_KEY", "private-nested-correction-key");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = count.clone();
    let app=Router::new().route("/chat/completions",post(move || {
        let index=seen.fetch_add(1,Ordering::SeqCst);
        async move {
            if index == 3 {
                std::future::pending::<()>().await;
            }
            let reply=json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":format!("nested-{index}"),"type":"function","function":{"name":"interrupted_fixture","arguments":"{"}}]},"finish_reason":"tool_calls"}]});
            ([("content-type","text/event-stream")],format!("data: {reply}\n\ndata: [DONE]\n\n")).into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config();
    cfg.provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    cfg.provider.model = "private-nested-correction-model".into();
    cfg.provider
        .model_context_tokens
        .insert(cfg.provider.model.clone(), 100_000);
    cfg.provider.auto_test_models = false;
    cfg.provider.max_retries = 0;
    cfg.roles
        .insert("worker".into(), crate::config::RoleCfg::default());
    struct Server(tokio::task::JoinHandle<()>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _server = Server(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    }));
    let f = Fixture::new(cfg);
    let cancel = CancellationToken::new();
    let flag = Arc::new(AtomicBool::new(false));
    let run = |task| {
        f.daemon.run_subagent_text(
            &f.session,
            &f.run,
            "private_parent",
            task,
            None,
            Some("role:worker"),
            &f.cfg,
            &flag,
            &cancel,
            1,
            None,
        )
    };
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run("complete this private task"),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(error
        .to_string()
        .starts_with("stuck: repeated daemon correction:"));
    assert!(error.to_string().contains("interrupted_fixture"));
    let stats = f.daemon.with_reader(|st| st.task_stats("worker")).unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].samples, 1);
    assert_eq!(stats[0].good, 0);
    assert_eq!(
        count.load(Ordering::SeqCst),
        3,
        "nested correction loops must stop independently of a global turn limit"
    );
    let agents = f
        .daemon
        .with_reader(|st| st.list_subagents(&f.session))
        .unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].status, "failed");
    let messages = f
        .daemon
        .with_reader(|st| st.subagent_messages(&agents[0].id))
        .unwrap();
    let call_ids: Vec<_> = messages
        .iter()
        .filter_map(|m| m["tool_calls"].as_array())
        .flatten()
        .map(|call| call["id"].clone())
        .collect();
    assert_eq!(call_ids.len(), 3);
    for id in call_ids {
        assert_eq!(
            messages
                .iter()
                .filter(|m| m["role"] == "tool"
                    && m["tool_call_id"] == id
                    && m["_is_error"] == true)
                .count(),
            1
        );
    }
    assert!(f
        .daemon
        .with_reader(|st| st.builtin_stats(None))
        .unwrap()
        .is_empty());

    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (result, ()) = tokio::join!(run("cancel this private task"), async {
            while count.load(Ordering::SeqCst) < 4 {
                tokio::task::yield_now().await;
            }
            flag.store(true, Ordering::SeqCst);
            cancel.cancel();
        });
        result.unwrap_err()
    })
    .await
    .unwrap();
    assert_eq!(cancelled.to_string(), "interrupted");
    let stats = f.daemon.with_reader(|st| st.task_stats("worker")).unwrap();
    assert_eq!(stats[0].samples, 1);
}
