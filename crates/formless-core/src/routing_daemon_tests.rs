//! Actual daemon producers, private loopback requests and guarded fixture state.
use super::*;
use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
#[path = "routing_exact_run_tests.rs"]
mod exact_run_tests;
#[derive(Clone, Copy)]
enum Mode {
    Fallback,
    FallbackToolCallRecovery,
    RouteSuccess,
    Neutral(u16),
    Pending,
    Held,
}
struct Fixture {
    daemon: Option<Arc<Daemon>>,
    root: std::path::PathBuf,
    cfg: Config,
    sid: String,
    posts: Arc<AtomicUsize>,
    models: Arc<StdMutex<Vec<String>>>,
    nested: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
    server: Option<tokio::task::JoinHandle<()>>,
}
impl Fixture {
    async fn new(env: &crate::credential_env::EnvGuard, mode: Mode) -> Self {
        env.set("FORMLESS_API_KEY", "private-routing-key");
        env.remove("FORMLESS_BASE_URL");
        env.remove("FORMLESS_MODEL");
        env.set("NO_PROXY", "127.0.0.1,localhost");
        let posts = Arc::new(AtomicUsize::new(0));
        let models = Arc::new(StdMutex::new(Vec::new()));
        let nested = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let turns = Arc::new(AtomicUsize::new(0));
        let app=Router::new().route("/chat/completions",post({let models=models.clone();let posts=posts.clone();let nested=nested.clone();let release=release.clone();move|Json(body):Json<Value>|{
            let models=models.clone();let posts=posts.clone();let nested=nested.clone();let release=release.clone();let turns=turns.clone();async move {
                let post_index=posts.fetch_add(1,Ordering::SeqCst);
                models.locked().push(body["model"].as_str().unwrap().to_string());
                assert!(matches!(body["model"].as_str(),Some("requested"|"served"|"agent-model"|"tool-model")),"unexpected physical identity: {}",body["model"]);
                if let Mode::Neutral(status)=mode {return (StatusCode::from_u16(status).unwrap(),Json(json!({"error":{"message":if status==400{"context_length_exceeded"}else{"private auth/rate/server failure"}},"usage":{"prompt_tokens":3,"completion_tokens":2,"cost":0.004}}))).into_response();}
                if (matches!(mode,Mode::Fallback)||matches!(mode,Mode::FallbackToolCallRecovery))&&body["model"]=="requested"&&(!matches!(mode,Mode::FallbackToolCallRecovery)||post_index==0){return(StatusCode::NOT_FOUND,Json(json!({"error":{"code":"model_not_found","message":"model not found"},"usage":{"prompt_tokens":3,"completion_tokens":2,"cost":0.004}}))).into_response();}
                if matches!(mode,Mode::Held) {
                    nested.notify_one();let Ok(permit)=release.acquire().await else{return StatusCode::SERVICE_UNAVAILABLE.into_response()};permit.forget();
                }
                if body["stream"]!=true {
                    assert_eq!(body["model"],"tool-model");nested.notify_one();
                    let Ok(permit)=release.acquire().await else{return StatusCode::SERVICE_UNAVAILABLE.into_response()};permit.forget();
                    return Json(json!({"choices":[{"message":{"content":"nested result"}}],"usage":{"prompt_tokens":3,"completion_tokens":2,"cost":0.3}})).into_response();
                }
                let event=if matches!(mode,Mode::FallbackToolCallRecovery)&&body["model"]=="served"&&post_index==1 {
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"fallback-call","type":"function","function":{"name":"recovery_tool","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"cost":0.006}})
                }else if matches!(mode,Mode::Pending)&&turns.fetch_add(1,Ordering::SeqCst)==0 {
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"private-pending-call","type":"function","function":{"name":"spender","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"cost":0.1}})
                }else{json!({"choices":[{"index":0,"delta":{"content":if matches!(mode,Mode::FallbackToolCallRecovery){"recovered"}else{"done"}},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"cost":if matches!(mode,Mode::Fallback){0.006}else{0.1}}})};
                ([("content-type","text/event-stream")],format!("data: {event}\n\ndata: [DONE]\n\n")).into_response()
            }
        }}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = std::env::temp_dir().join(format!("fl-routing-daemon-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        let mut cfg = Config::default();
        cfg.provider.base_url = base.clone();
        cfg.provider.model = match mode {
            Mode::Pending => "agent-model",
            Mode::FallbackToolCallRecovery | Mode::RouteSuccess => "auto",
            _ => "requested",
        }
        .into();
        cfg.provider.max_retries = 0;
        cfg.provider.max_backoff_secs = 0;
        cfg.provider.first_byte_timeout_secs = 0;
        cfg.provider.auto_test_models = false;
        if matches!(mode, Mode::Fallback | Mode::FallbackToolCallRecovery) {
            cfg.provider.fallback_models = vec!["served".into()];
        }
        if matches!(mode, Mode::FallbackToolCallRecovery | Mode::RouteSuccess) {
            cfg.provider.routing_models = vec!["requested".into()];
        }
        cfg.naming.enabled = false;
        cfg.skills.auto_create = false;
        cfg.security.secure = false;
        cfg.tools.pending_threshold_secs = 0;
        if matches!(mode, Mode::Pending) {
            cfg.roles.insert(
                "worker".into(),
                crate::config::RoleCfg {
                    model: "agent-model".into(),
                    ..Default::default()
                },
            );
        }
        cfg.save(&paths).unwrap();
        let daemon = Arc::new(Daemon::new(paths).unwrap());
        assert_eq!(
            daemon.config().unwrap().provider.base_url,
            base,
            "private effective endpoint"
        );
        let sid = daemon.with_store(|st| st.create_session(None)).unwrap().id;
        if matches!(mode, Mode::Pending) {
            daemon
                .with_store(|st| st.set_session_model(&sid, Some("role:worker".to_string()), None))
                .unwrap();
        }
        Self {
            daemon: Some(daemon),
            root,
            cfg,
            sid,
            posts,
            models,
            nested,
            release,
            server: Some(server),
        }
    }
    fn daemon(&self) -> &Arc<Daemon> {
        self.daemon.as_ref().unwrap()
    }
    async fn send(&self) {
        self.daemon()
            .handle(Request::SendMessage {
                session_id: self.sid.clone(),
                content: "answer the private fixture".into(),
                mode: SendMode::Send,
                client_msg_id: None,
            })
            .await
            .unwrap();
    }
    async fn idle(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.daemon().runs.locked().contains_key(&self.sid) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("private Run did not stop");
    }
    async fn shutdown(mut self) {
        self.stop();
        let daemon = self.daemon.take().unwrap();
        let weak = Arc::downgrade(&daemon);
        drop(daemon);
        tokio::time::timeout(Duration::from_secs(10), async {
            while weak.strong_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("private producer retained daemon");
        if let Some(server) = self.server.take() {
            server.abort();
            let _ = server.await;
        }
    }
    fn stop(&self) {
        self.release.close();
        if let Some(daemon) = &self.daemon {
            daemon.shutdown.cancel();
            for run in daemon.runs.locked().values() {
                run.cancel.cancel();
                run.cancel_flag.store(true, Ordering::SeqCst);
            }
            for entry in daemon.pending.locked().values() {
                entry.cancel.cancel();
            }
        }
    }
}

#[test]
fn assistant_turn_metadata_keeps_tool_calls_and_uses_attempt_provenance() {
    let mut tool_meta = json!({"tool_calls": [{"id": "call-1"}]});
    add_served_model_meta(&mut tool_meta, "requested", Some("picked"), "picked", false);
    assert_eq!(tool_meta["tool_calls"][0]["id"], "call-1");
    assert_eq!(tool_meta["model"]["name"], "picked");
    assert_eq!(tool_meta["model"]["via"], "routing:picked");
    assert_eq!(tool_meta["model"]["requested"], "requested");

    let mut fallback_meta = json!({});
    add_served_model_meta(&mut fallback_meta, "requested", None, "fallback", true);
    assert_eq!(fallback_meta["model"]["via"], "fallback");

    let mut unchanged = json!({});
    add_served_model_meta(&mut unchanged, "requested", None, "requested", false);
    assert!(unchanged.get("model").is_none());
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop();
        if let Some(server) = self.server.take() {
            server.abort();
        }
        drop(self.daemon.take());
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn send_main_backend_fixture(daemon: &Arc<Daemon>, session_id: &str, content: &str) {
    daemon
        .handle(Request::SendMessage {
            session_id: session_id.into(),
            content: content.into(),
            mode: SendMode::Send,
            client_msg_id: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while daemon.runs.locked().contains_key(session_id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Main Chat backend fixture did not finish");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_chat_backend_selected_provider_survives_restart_and_does_not_redirect_topics() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut f = Fixture::new(&env, Mode::RouteSuccess).await;
    f.cfg.provider.model = "requested".into();
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let endpoint = Router::new().route("/chat/completions", post(move |Json(body): Json<Value>| {
        let sent = sent.clone();
        async move {
            sent.send(body).unwrap();
            ([
                ("content-type", "text/event-stream")
            ], "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Named Main reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut named = f.cfg.provider.clone();
    named.base_url = format!("http://{}", listener.local_addr().unwrap());
    named.routing_models.clear();
    named.model = "served".into();
    f.cfg.providers.insert("alternate".into(), named);
    let named_server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let paths = f.daemon().paths.clone();
    f.cfg.save(&paths).unwrap();
    drop(f.daemon.take());
    f.daemon = Some(Arc::new(Daemon::new(paths.clone()).unwrap()));
    let daemon = f.daemon();
    let main = daemon.with_store(Store::main_chat).unwrap();
    let source = daemon
        .with_store(|st| st.append_message(&main.id, "user", "Topic-only request"))
        .unwrap();
    let topic = daemon
        .propose_topic_request(&formless_protocol::TopicProposalRequest {
            parent_topic_id: None,
            source_session_id: main.id.clone(),
            message_ids: vec![source.id],
            features: vec![],
            name: "Routing isolation".into(),
            workspace: None,
            outline: vec![],
        })
        .unwrap();
    let topic = daemon.with_store(|st| st.approve_topic(&topic.id)).unwrap();
    let topic_session = topic.topic_session_id.unwrap();
    let backend = MainChatBackend::Provider {
        name: "alternate".into(),
        model: Some("agent-model".into()),
        effort: Some("high".into()),
    };
    daemon
        .handle(Request::SetMainChatBackend {
            backend: backend.clone(),
        })
        .await
        .unwrap();
    drop(f.daemon.take());
    f.daemon = Some(Arc::new(Daemon::new(paths).unwrap()));
    let daemon = f.daemon();
    assert_eq!(
        daemon.handle(Request::GetMainChatBackend).await.unwrap(),
        json!(backend)
    );
    let inventory: MainChatBackends =
        serde_json::from_value(daemon.handle(Request::ListMainChatBackends).await.unwrap())
            .unwrap();
    assert_eq!(inventory.selected, backend);
    assert!(inventory
        .providers
        .iter()
        .any(|provider| provider.name == "alternate" && provider.model == "served"));
    assert!(inventory
        .harnesses
        .iter()
        .any(|harness| harness.kind == HarnessKind::Claude));
    let quote = daemon
        .handle(Request::ForecastRun {
            input: ForecastInput {
                session_id: Some(main.id.clone()),
                draft: "A Main Chat turn".into(),
                ..Default::default()
            },
            for_send: true,
        })
        .await
        .unwrap();
    let confirmation = quote["confirmation_id"].as_str().unwrap().to_owned();
    daemon
        .handle(Request::SetMainChatBackend {
            backend: MainChatBackend::Provider {
                name: "alternate".into(),
                model: Some("another-model".into()),
                effort: Some("high".into()),
            },
        })
        .await
        .unwrap();
    let error = daemon
        .handle(Request::ConfirmForecast { id: confirmation })
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("forecast inputs changed"),
        "{error:#}"
    );
    daemon
        .handle(Request::SetMainChatBackend { backend })
        .await
        .unwrap();
    send_main_backend_fixture(daemon, &main.id, "A Main Chat turn").await;
    send_main_backend_fixture(daemon, &topic_session, "A Topic Chat turn").await;
    let received_main = received
        .try_recv()
        .expect("named endpoint did not receive Main Chat");
    assert_eq!(received_main["model"], "agent-model");
    assert_eq!(received_main["reasoning_effort"], "high");
    assert!(received.try_recv().is_err());
    assert_eq!(*f.models.locked(), ["requested"]);
    named_server.abort();
    f.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_chat_backend_fake_harness_receives_only_main_transcript_in_private_scratch() {
    use std::os::unix::fs::PermissionsExt;

    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::RouteSuccess).await;
    let daemon = f.daemon();
    let main = daemon.with_store(Store::main_chat).unwrap();
    daemon
        .with_store(|st| {
            st.append_message(&main.id, "assistant", "Earlier Main reply")?;
            st.append_message(&f.sid, "user", "Other session text")?;
            Ok(())
        })
        .unwrap();
    let exe = f.root.join("main-backend-claude");
    std::fs::write(
        &exe,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "fixture 1.0"; exit; fi
if [ "$1" = "auth" ]; then echo '{"loggedIn":true}'; exit; fi
test "$(stat -c %a . 2>/dev/null || stat -f %Lp .)" = 700 || exit 10
test -z "${FORMLESS_TOPIC_CAPABILITY:-}" || exit 11
test "$5" = "--mcp-config" && test "$6" = '{"mcpServers":{}}' || exit 12
test "$7" = "--permission-mode" && test "$8" = "plan" || exit 13
test "$#" = 10 || exit 16
prompt=$(cat)
case "$prompt" in *"Earlier Main reply"*"Next Main request"*) ;; *) exit 14 ;; esac
case "$prompt" in *"Other session text"*) exit 15 ;; esac
echo '{"result":"Harness Main reply","session_id":"fixture-main"}'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    env.set("FORMLESS_TOPIC_CLAUDE_EXE", &exe);
    env.set(
        "FORMLESS_TOPIC_CAPABILITY",
        "fake-inherited-topic-capability",
    );
    daemon
        .handle(Request::SetMainChatBackend {
            backend: MainChatBackend::Harness {
                harness: formless_protocol::HarnessKind::Claude,
                acp_agent: None,
            },
        })
        .await
        .unwrap();
    send_main_backend_fixture(daemon, &main.id, "Next Main request").await;
    let messages = daemon.with_reader(|st| st.list_messages(&main.id)).unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message.content == "Harness Main reply"),
        "{messages:?}"
    );
    env.set("FORMLESS_TOPIC_CLAUDE_EXE", f.root.join("missing"));
    let error = daemon
        .handle(Request::SendMessage {
            session_id: main.id.clone(),
            content: "Not recorded".into(),
            mode: SendMode::Send,
            client_msg_id: None,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not ready"), "{error}");
    assert!(!daemon
        .with_reader(|st| st.list_messages(&main.id))
        .unwrap()
        .iter()
        .any(|m| m.content == "Not recorded"));
    assert_eq!(f.posts.load(Ordering::SeqCst), 0);
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_run_fallback_records_served_quality_and_all_billed_physical_spend() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::Fallback).await;
    f.send().await;
    f.idle().await;
    let messages = f
        .daemon()
        .with_reader(|st| st.list_messages(&f.sid))
        .unwrap();
    let answer = messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant" && !message.content.is_empty())
        .unwrap();
    let metadata: Value = serde_json::from_str(answer.meta.as_deref().unwrap()).unwrap();
    assert_eq!(metadata["model"]["name"], "served");
    assert_eq!(metadata["model"]["via"], "fallback");
    assert_eq!(metadata["model"]["requested"], "requested");
    tokio::time::timeout(Duration::from_secs(10), async {
        while Arc::strong_count(f.daemon()) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.daemon().flush_routing().unwrap();
    let stats = f
        .daemon()
        .with_reader(|st| st.routing_call_stats(&f.cfg, "default", chrono::Utc::now()))
        .unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].model, "served");
    assert_eq!(stats[0].good, 1);
    assert!((stats[0].usd.unwrap() - 0.01).abs() < 1e-12);
    assert_eq!(f.posts.load(Ordering::SeqCst), 2);
    let ledger = f.daemon().usage_info(Some(&f.sid), None, &f.cfg).unwrap();
    assert!(
        (ledger.cost.unwrap() - 0.01).abs() < 1e-12,
        "routing cannot bill again"
    );
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_routed_fallback_tool_call_keeps_failover_metadata_through_recovery() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::FallbackToolCallRecovery).await;
    let migrated = f.daemon().config().unwrap();
    assert_eq!(migrated.provider.model, "role:primary");
    assert_eq!(migrated.roles["primary"].model, "auto");
    let (created, ok) = f
        .daemon()
        .call_tool_direct_outcome(
            &f.sid,
            "create_tool",
            json!({
                "name": "recovery_tool",
                "description": "fallback recovery fixture",
                "input_schema": {"type": "object"},
                "output_schema": {},
                "implementation_js": "function run(){return {text:'tool complete'};}",
                "capabilities": []
            }),
        )
        .await;
    assert!(ok && created.contains("created"), "{created}");

    f.send().await;
    f.idle().await;
    assert_eq!(*f.models.locked(), ["requested", "served", "served"]);
    let messages = f
        .daemon()
        .with_reader(|st| st.list_messages(&f.sid))
        .unwrap();
    let tool_turn = messages
        .iter()
        .find(|message| {
            message.role == "assistant"
                && message
                    .meta
                    .as_deref()
                    .and_then(|meta| serde_json::from_str::<Value>(meta).ok())
                    .is_some_and(|meta| meta["tool_calls"].is_array())
        })
        .unwrap();
    let tool_meta: Value = serde_json::from_str(tool_turn.meta.as_deref().unwrap()).unwrap();
    assert_eq!(tool_meta["model"]["requested"], "requested");
    assert_eq!(tool_meta["model"]["name"], "served");
    assert_eq!(tool_meta["model"]["via"], "fallback");
    let answer = messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant" && message.content == "recovered")
        .unwrap();
    let answer_meta: Value = serde_json::from_str(answer.meta.as_deref().unwrap()).unwrap();
    assert_eq!(answer_meta["model"]["requested"], "requested");
    assert_eq!(answer_meta["model"]["name"], "served");
    assert_eq!(answer_meta["model"]["via"], "fallback");
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migrated_primary_role_route_success_records_selected_model() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::RouteSuccess).await;
    let migrated = f.daemon().config().unwrap();
    assert_eq!(migrated.provider.model, "role:primary");
    assert_eq!(migrated.roles["primary"].model, "auto");

    f.send().await;
    f.idle().await;
    assert_eq!(*f.models.locked(), ["requested"]);
    let answer = f
        .daemon()
        .with_reader(|st| st.list_messages(&f.sid))
        .unwrap()
        .into_iter()
        .rev()
        .find(|message| message.role == "assistant" && message.content == "done")
        .unwrap();
    let meta: Value = serde_json::from_str(answer.meta.as_deref().unwrap()).unwrap();
    assert_eq!(meta["model"]["name"], "requested");
    assert_eq!(meta["model"]["requested"], "requested");
    assert_eq!(meta["model"]["via"], "routing:requested");
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_terminal_auth_rate_context_and_server_failures_remain_neutral_not_free() {
    let env = crate::credential_env::EnvGuard::isolated();
    for status in [400, 401, 403, 429, 503] {
        let f = Fixture::new(&env, Mode::Neutral(status)).await;
        f.send().await;
        f.idle().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while Arc::strong_count(f.daemon()) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        f.daemon().flush_routing().unwrap();
        assert!(
            f.daemon()
                .with_reader(|st| st.routing_call_stats(&f.cfg, "default", chrono::Utc::now()))
                .unwrap()
                .is_empty(),
            "status{status}"
        );
        assert_eq!(f.posts.load(Ordering::SeqCst), 1);
        assert!(
            (f.daemon()
                .usage_info(Some(&f.sid), None, &f.cfg)
                .unwrap()
                .cost
                .unwrap()
                - 0.004)
                .abs()
                < 1e-12
        );
        f.shutdown().await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn real_pending_tool_pins_role_cost_until_last_handle_owner_without_relabeling_model() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::Pending).await;
    let (created,ok)=f.daemon().call_tool_direct_outcome(&f.sid,"create_tool",json!({"name":"spender","description":"private routing ownership fixture","input_schema":{"type":"object"},"output_schema":{},"implementation_js":"function run(){return {text:llm.complete('nested',{model:'tool-model'})};}","capabilities":["llm"]})).await;
    assert!(ok && created.contains("created"), "{created}");
    assert_eq!(
        f.posts.load(Ordering::SeqCst),
        0,
        "save-gate smoke remains private/stubbed"
    );
    f.send().await;
    tokio::time::timeout(Duration::from_secs(10), f.nested.notified())
        .await
        .expect("real nested model POST missing");
    f.idle().await;
    let (handle, task_weak, task_id) = {
        let pending = f.daemon().pending.locked();
        assert_eq!(pending.len(), 1);
        let (handle, entry) = pending.iter().next().unwrap();
        (
            handle.clone(),
            Arc::downgrade(entry.routing_task.as_ref().expect("pending task owner")),
            entry.routing_task.as_ref().unwrap().id().to_string(),
        )
    };
    f.daemon().flush_routing().unwrap();
    assert!(
        f.daemon()
            .with_reader(|st| st.routing_task_stats(
                &f.cfg,
                "worker",
                "default",
                chrono::Utc::now()
            ))
            .unwrap()
            .is_empty(),
        "closed is not final while pending owns unpaid work"
    );
    assert!(
        f.daemon()
            .pending
            .locked()
            .get(&handle)
            .unwrap()
            .abandoned
            .load(Ordering::SeqCst),
        "real Runloop auto-abandons after its pending reminder"
    );
    f.release.add_permits(1);
    // Arc reaches strong_count=0 before Task::drop publishes Final. A
    // nonblocking flush also intentionally skips another in-progress batch.
    // Synchronize on the actual durable receipt, not either intermediate
    // lifecycle observation. Eligibility/cost assertions remain below.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if task_weak.strong_count() == 0 {
                f.daemon().flush_routing().unwrap();
                if f.daemon()
                    .with_reader(|st| st.routing_task_final_persisted(&task_id))
                    .unwrap()
                {
                    break;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("abandoned executor did not release its last owner and persist Final");
    assert!(!f.daemon().pending.locked().contains_key(&handle));
    assert_eq!(task_weak.strong_count(), 0);
    let stats = f
        .daemon()
        .with_reader(|st| st.routing_task_stats(&f.cfg, "worker", "default", chrono::Utc::now()))
        .unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].model, "agent-model");
    assert_eq!(stats[0].good, 1);
    assert!((stats[0].usd.unwrap() - 0.6).abs() < 1e-12);
    assert_eq!(f.posts.load(Ordering::SeqCst), 4);
    assert!(
        (f.daemon()
            .usage_info(Some(&f.sid), None, &f.cfg)
            .unwrap()
            .cost
            .unwrap()
            - 0.6)
            .abs()
            < 1e-12
    );
    let run = f
        .daemon()
        .with_reader(|st| st.last_run(&f.sid))
        .unwrap()
        .unwrap()
        .0;
    f.daemon()
        .with_store(|st| st.rate_run(&f.sid, Some(&run), "bad", None))
        .unwrap();
    assert_eq!(
        f.daemon()
            .with_reader(|st| st.routing_task_stats(
                &f.cfg,
                "worker",
                "default",
                chrono::Utc::now()
            ))
            .unwrap()[0]
            .good,
        0
    );
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn nested_llm_role_routing_decision_keeps_its_run_context() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::Pending).await;
    let mut cfg = f.cfg.clone();
    cfg.roles.insert(
        "nested".into(),
        crate::config::RoleCfg {
            model: "auto".into(),
            candidates: vec!["tool-model".into()],
            ..Default::default()
        },
    );
    cfg.save(&f.daemon().paths).unwrap();
    let (created, ok) = f
        .daemon()
        .call_tool_direct_outcome(
            &f.sid,
            "create_tool",
            json!({
                "name":"spender",
                "description":"private routing scope fixture",
                "input_schema":{"type":"object"},
                "output_schema":{},
                "implementation_js":"function run(){return {text:llm.complete('nested',{model:'role:nested'})};}",
                "capabilities":["llm"]
            }),
        )
        .await;
    assert!(ok && created.contains("created"), "{created}");

    f.send().await;
    tokio::time::timeout(Duration::from_secs(10), f.nested.notified())
        .await
        .expect("nested model POST missing");
    f.idle().await;
    let st = f
        .daemon()
        .with_reader(|st| {
            let run_id = st.last_run(&f.sid)?.unwrap().0;
            let pending = f.daemon().pending.locked();
            let task_id = pending
                .values()
                .next()
                .and_then(|entry| entry.routing_task.as_ref())
                .map(|task| task.id().to_string())
                .unwrap();
            Ok((run_id, task_id, st.routing_decisions(100)?))
        })
        .unwrap();
    let (run_id, task_id, decisions) = st;
    let decision = decisions
        .into_iter()
        .find(|decision| decision["kind"] == "role:nested")
        .unwrap();
    assert_eq!(decision["run_id"], run_id);
    assert_eq!(decision["task_id"], task_id);
    f.release.add_permits(1);
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn subagent_role_routing_decision_matches_its_child_call() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::Pending).await;
    let mut cfg = f.cfg.clone();
    cfg.roles.insert(
        "nested".into(),
        crate::config::RoleCfg {
            model: "auto".into(),
            candidates: vec!["tool-model".into()],
            ..Default::default()
        },
    );
    cfg.save(&f.daemon().paths).unwrap();
    let (created, ok) = f
        .daemon()
        .call_tool_direct_outcome(
            &f.sid,
            "create_tool",
            json!({
                "name":"spender",
                "description":"private sub-agent routing scope fixture",
                "input_schema":{"type":"object"},
                "output_schema":{},
                "implementation_js":"async function run(){return {text:await agents.run('nested task',{role:'nested'})};}",
                "capabilities":["agent"]
            }),
        )
        .await;
    assert!(ok && created.contains("created"), "{created}");

    f.send().await;
    f.idle().await;
    f.daemon().flush_routing().unwrap();
    assert!(f.models.locked().iter().any(|model| model == "tool-model"));
    let decisions = f
        .daemon()
        .with_reader(|st| st.routing_decisions(100))
        .unwrap();
    let decision = decisions
        .iter()
        .find(|decision| decision["kind"] == "role:nested")
        .unwrap();
    assert_eq!(decision["picked"], "tool-model");
    assert_eq!(decision["served_model"], "tool-model");
    assert_eq!(decision["failover"], false);
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn inherited_session_auto_subagent_resolves_model_inside_child_scope() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::Pending).await;
    let mut cfg = f.cfg.clone();
    cfg.provider.routing_models = vec!["tool-model".into()];
    cfg.save(&f.daemon().paths).unwrap();
    f.daemon()
        .with_store(|st| st.set_session_model(&f.sid, Some("auto".into()), None))
        .unwrap();
    let (created, ok) = f
        .daemon()
        .call_tool_direct_outcome(
            &f.sid,
            "create_tool",
            json!({
                "name":"spender",
                "description":"inherited Session-auto sub-agent routing fixture",
                "input_schema":{"type":"object"},
                "output_schema":{},
                "implementation_js":"async function run(){return {text:await agents.run('nested task')};}",
                "capabilities":["agent"]
            }),
        )
        .await;
    assert!(ok && created.contains("created"), "{created}");

    f.send().await;
    f.idle().await;
    f.daemon().flush_routing().unwrap();
    let decisions = f
        .daemon()
        .with_reader(|st| st.routing_decisions(100))
        .unwrap();
    let auto_decisions: Vec<_> = decisions
        .iter()
        .filter(|decision| {
            decision["kind"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("auto"))
        })
        .collect();
    assert!(
        auto_decisions.len() >= 2,
        "autos={auto_decisions:?}, all={decisions:?}, models={:?}",
        f.models.locked()
    );
    assert!(
        auto_decisions.iter().all(|decision| {
            decision["picked"] == "tool-model" && decision["served_model"] == "tool-model"
        }),
        "{auto_decisions:?}"
    );
    let task_ids: Vec<_> = auto_decisions
        .iter()
        .filter_map(|decision| decision["task_id"].as_str())
        .collect();
    assert!(task_ids.len() >= 2, "{auto_decisions:?}");
    assert_ne!(task_ids[0], task_ids[1], "{auto_decisions:?}");
    f.shutdown().await;
}

#[tokio::test]
async fn selection_resolves_alias_chains_and_admitted_role_identity_without_http() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::Fallback).await;
    let mut cfg = f.cfg.clone();
    cfg.provider.aliases.insert("first".into(), "second".into());
    cfg.provider
        .aliases
        .insert("second".into(), "requested".into());
    let target = f
        .daemon()
        .target(&cfg, &f.sid, Some("first"))
        .await
        .unwrap();
    assert_eq!(target.model, "requested");
    assert_eq!(
        f.daemon()
            .resolve_model_named(&target.model, &cfg, target.provider.name(), false)
            .unwrap(),
        "requested"
    );
    cfg.roles.insert(
        "worker".into(),
        crate::config::RoleCfg {
            model: "served".into(),
            ..Default::default()
        },
    );
    f.daemon().run_admissions.locked().insert(
        "admitted-private-run".into(),
        Arc::new(RunAdmission {
            pipeline: None,
            harness: None,
            cfg: cfg.clone(),
            requested: "role:worker".into(),
            resolved_model: "served".into(),
            provider_name: None,
            routing_pick: None,
            effort: None,
            recovery_messages: vec![],
            resumed_from: None,
            first_message_seq: 0,
            first: StdMutex::new(None),
        }),
    );
    let task = f
        .daemon()
        .routing_task_for_run(&f.sid, "admitted-private-run")
        .unwrap();
    assert_eq!(
        task.role(),
        Some("worker"),
        "admission is authoritative even when Session keeps a different model"
    );
    task.finish(crate::routing_task_observation::TaskOutcome::Neutral(
        crate::routing_observation::Neutral::Cancelled,
    ));
    drop(task);
    f.daemon()
        .run_admissions
        .locked()
        .remove("admitted-private-run");
    assert_eq!(f.posts.load(Ordering::SeqCst), 0);
    drop(target);
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_interrupt_drops_header_wait_without_quality_or_a_fabricated_known_cost() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::Held).await;
    f.send().await;
    tokio::time::timeout(Duration::from_secs(10), f.nested.notified())
        .await
        .unwrap();
    f.daemon()
        .handle(Request::InterruptRun {
            session_id: f.sid.clone(),
        })
        .await
        .unwrap();
    f.idle().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while Arc::strong_count(f.daemon()) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.daemon().flush_routing().unwrap();
    assert!(f
        .daemon()
        .with_reader(|st| st.routing_call_stats(&f.cfg, "default", chrono::Utc::now()))
        .unwrap()
        .is_empty());
    assert_eq!(f.posts.load(Ordering::SeqCst), 1);
    assert!(
        f.daemon()
            .usage_info(Some(&f.sid), None, &f.cfg)
            .unwrap()
            .cost
            .is_none(),
        "no reported usage is not a zero-dollar complete response"
    );
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_pending_map_alone_retains_exact_role_task_after_real_late_http() {
    // The normal Run loop deliberately auto-abandons unfinished work. Use an
    // actual PendingEntry callback owner here to isolate the *completed* map
    // lifetime, while both responsible and late resource requests use HTTP.
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, Mode::Fallback).await;
    let daemon = f.daemon();
    let run = daemon.with_store(|st| st.create_run(&f.sid)).unwrap();
    let task = crate::routing_task_observation::Task::with_recorder(
        "worker",
        None,
        daemon.routing_recorder.clone(),
    )
    .unwrap();
    let weak = Arc::downgrade(&task);
    let p = daemon.provider(&f.cfg).await.unwrap();
    crate::routing_task_observation::scope(Some(task.clone()), async {
        let call =
            crate::routing_observation::Call::responsible_step(daemon.routing_recorder.call_sink());
        let reply = crate::routing_observation::scope(
            call.clone(),
            counted(
                "routing-private",
                &f.sid,
                &run,
                p.chat_stream(
                    &[],
                    &[],
                    "requested",
                    None,
                    &CancellationToken::new(),
                    |_, _| {},
                ),
            ),
        )
        .await;
        Daemon::finish_chat_observation(&call, &p, &reply, false);
        assert_eq!(reply.unwrap().model_used, "served");
        drop(call);
    })
    .await;
    daemon
        .with_store(|st| {
            st.record_task_with_id(
                task.id(),
                "worker",
                "served",
                &f.sid,
                &run,
                "",
                10,
                0,
                1,
                "completed",
            )
        })
        .unwrap();
    let handle = uuid::Uuid::new_v4().to_string();
    let entry = Arc::new(PendingEntry {
        progress: Arc::new(Default::default()),
        _pipeline: StdMutex::new(None),
        routing_task: Some(task.clone()),
        taint_scope: daemon.taint_scope(&f.sid, &run),
        tool_name: "controlled-private-resource".into(),
        run_id: run.clone(),
        started_ms: epoch_ms(),
        session_id: f.sid.clone(),
        result: StdMutex::new(None),
        delivered: AtomicBool::new(false),
        abandoned: AtomicBool::new(false),
        stalled_noted: AtomicBool::new(false),
        activity: Arc::new(std::sync::atomic::AtomicU64::new(epoch_ms())),
        notify: tokio::sync::Notify::new(),
        cancel: CancellationToken::new(),
        order: 0,
    });
    daemon
        .pending
        .locked()
        .insert(handle.clone(), entry.clone());
    let job = {
        let daemon = daemon.clone();
        let sid = f.sid.clone();
        let handle = handle.clone();
        let scoped = entry.routing_task.clone();
        tokio::spawn(crate::routing_task_observation::scope(scoped, async move {
            let result = counted(
                "routing-private",
                &sid,
                &run,
                p.complete_result(&[], "tool-model", None),
            )
            .await
            .unwrap();
            daemon.complete_pending(&handle, &entry, true, result.text);
        }))
    };
    tokio::time::timeout(Duration::from_secs(10), f.nested.notified())
        .await
        .expect("private late physical HTTP did not start");
    task.finish(crate::routing_task_observation::TaskOutcome::Completed);
    drop(task);
    daemon.flush_routing().unwrap();
    assert!(daemon
        .with_reader(|st| st.routing_task_stats(&f.cfg, "worker", "default", chrono::Utc::now()))
        .unwrap()
        .is_empty());
    f.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(10), job)
        .await
        .unwrap()
        .unwrap();
    // All producer/local Task and Entry Arcs have gone. A borrowed map lookup
    // proves ownership without creating another strong lease across an await.
    {
        let pending = daemon.pending.locked();
        let entry = pending.get(&handle).unwrap();
        assert!(entry.result.locked().is_some());
        assert_eq!(Arc::strong_count(entry), 1);
        assert_eq!(Arc::strong_count(entry.routing_task.as_ref().unwrap()), 1);
    }
    assert_eq!(weak.strong_count(), 1);
    daemon
        .handle(Request::AbandonInvocation { handle })
        .await
        .unwrap();
    assert!(weak.upgrade().is_none());
    daemon.flush_routing().unwrap();
    let stats = daemon
        .with_reader(|st| st.routing_task_stats(&f.cfg, "worker", "default", chrono::Utc::now()))
        .unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].model, "served");
    assert!((stats[0].usd.unwrap() - 0.31).abs() < 1e-12);
    assert_eq!(stats[0].total_tokens, Some(15.0));
    assert_eq!(f.posts.load(Ordering::SeqCst), 3);
    assert!(
        (daemon
            .usage_info(Some(&f.sid), None, &f.cfg)
            .unwrap()
            .cost
            .unwrap()
            - 0.31)
            .abs()
            < 1e-12
    );
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_admitted_alias_forecast_and_role_identity_reach_the_same_wire_model() {
    let env = crate::credential_env::EnvGuard::isolated();
    for role in [false, true] {
        let mut f = Fixture::new(&env, Mode::Held).await;
        f.cfg
            .provider
            .aliases
            .insert("first".into(), "requested".into());
        f.cfg
            .provider
            .aliases
            .insert("requested".into(), "served".into());
        f.cfg
            .provider
            .aliases
            .insert("served".into(), "agent-model".into());
        f.cfg.provider.model = "first".into();
        if role {
            f.cfg.roles.insert(
                "worker".into(),
                crate::config::RoleCfg {
                    model: "first".into(),
                    ..Default::default()
                },
            );
            f.daemon()
                .with_store(|st| st.set_session_model(&f.sid, Some("role:worker".into()), None))
                .unwrap();
        }
        f.cfg.save(&f.daemon().paths).unwrap();
        let input = ForecastInput {
            session_id: Some(f.sid.clone()),
            draft: "answer the private fixture".into(),
            ..Default::default()
        };
        let forecast = f
            .daemon()
            .handle(Request::ForecastRun {
                input: input.clone(),
                for_send: false,
            })
            .await
            .unwrap();
        assert_eq!(
            forecast["basis"]["model"], "agent-model",
            "raw/default and role alias chains resolve to a fixed point"
        );
        let consent = f
            .daemon()
            .handle(Request::ForecastRun {
                input,
                for_send: true,
            })
            .await
            .unwrap();
        assert_eq!(consent["basis"]["model"], "agent-model");
        f.daemon()
            .handle(Request::ConfirmForecast {
                id: consent["confirmation_id"].as_str().unwrap().into(),
            })
            .await
            .unwrap();
        assert_eq!(
            f.posts.load(Ordering::SeqCst),
            0,
            "forecasts/confirmation remain local"
        );
        f.send().await;
        tokio::time::timeout(Duration::from_secs(10), f.nested.notified())
            .await
            .unwrap();
        assert_eq!(
            *f.models.locked(),
            vec!["agent-model".to_string()],
            "admission and Provider serialization must preserve the resolved model"
        );
        f.release.add_permits(1);
        f.idle().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while Arc::strong_count(f.daemon()) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        f.daemon().flush_routing().unwrap();
        let stats = f
            .daemon()
            .with_reader(|st| st.routing_call_stats(&f.cfg, "default", chrono::Utc::now()))
            .unwrap();
        assert_eq!(stats[0].model, "agent-model");
        assert_eq!(stats[0].good, 1);
        assert_eq!(stats[0].usd, Some(0.1));
        f.shutdown().await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_resolved_primary_preserves_independently_aliased_configured_fallbacks() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut f = Fixture::new(&env, Mode::Fallback).await;
    f.cfg.provider.model = "first".into();
    f.cfg
        .provider
        .aliases
        .insert("first".into(), "requested-alias".into());
    f.cfg
        .provider
        .aliases
        .insert("requested-alias".into(), "requested".into());
    f.cfg
        .provider
        .aliases
        .insert("served".into(), "fallback-alias".into());
    f.cfg
        .provider
        .aliases
        .insert("fallback-alias".into(), "agent-model".into());
    f.cfg
        .provider
        .model_context_tokens
        .insert("first".into(), 32_000);
    f.cfg
        .provider
        .model_audio_input
        .insert("first".into(), true);
    f.cfg.provider.model_pdf_input.insert("first".into(), true);
    f.cfg.provider.model_meta.insert(
        "first".into(),
        crate::config::ModelMetaCfg {
            vision: Some(true),
            ..Default::default()
        },
    );
    // Resolve the primary and configured fallback chains independently; a
    // naive alias-map clear would erase the fallback mapping.
    f.cfg.provider.fallback_models = vec!["served".into()];
    f.cfg.save(&f.daemon().paths).unwrap();
    let raw = f.daemon().provider(&f.cfg).await.unwrap();
    let scoped = raw.resolved_dispatch("requested");
    assert_eq!(
        raw.settings().aliases,
        f.cfg.provider.aliases,
        "raw Provider API unchanged"
    );
    assert!(scoped.settings().aliases.is_empty());
    assert_eq!(scoped.settings().fallback_models, vec!["agent-model"]);
    assert_eq!(scoped.settings().context_for("requested"), 32_000);
    assert!(scoped.settings().accepts_audio_input("requested"));
    assert!(scoped.settings().accepts_pdf_input("requested"));
    assert!(crate::provider::model_sends_images(
        scoped.settings(),
        "requested"
    ));
    drop(raw);
    drop(scoped);
    f.send().await;
    f.idle().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while Arc::strong_count(f.daemon()) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *f.models.locked(),
        vec!["requested".to_string(), "agent-model".to_string()]
    );
    f.daemon().flush_routing().unwrap();
    let stats = f
        .daemon()
        .with_reader(|st| st.routing_call_stats(&f.cfg, "default", chrono::Utc::now()))
        .unwrap();
    assert_eq!(stats[0].model, "agent-model");
    assert!((stats[0].usd.unwrap() - 0.01).abs() < 1e-12);
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolved_dispatch_keeps_frozen_model_when_alias_is_retargeted() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut f = Fixture::new(&env, Mode::Neutral(400)).await;
    f.cfg
        .provider
        .aliases
        .insert("requested".into(), "served".into());
    f.cfg.save(&f.daemon().paths).unwrap();
    let raw = f.daemon().provider(&f.cfg).await.unwrap();
    let dispatch = raw.resolved_dispatch("requested");
    assert_eq!(raw.settings().resolve_alias("requested"), "served");
    assert!(dispatch.settings().aliases.is_empty());

    let response = dispatch
        .complete(
            &[json!({"role":"user","content":"freeze"})],
            "requested",
            None,
        )
        .await;
    assert!(response.is_err());
    assert_eq!(*f.models.locked(), ["requested"]);
    f.shutdown().await;
}
