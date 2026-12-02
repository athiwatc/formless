use super::*;
use axum::response::IntoResponse;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct MockProvider {
    calls: AtomicUsize,
    responses: AtomicUsize,
    phase: AtomicUsize,
    requested_models: Mutex<Vec<String>>,
}

fn response(model: &str, calls: Option<Vec<Value>>) -> Value {
    let choices = match calls {
        Some(calls) => {
            json!([{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}])
        }
        None => json!([{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]),
    };
    json!({"model":"requested-envelope","meta":{"model":model},"choices":choices,"usage":{"prompt_tokens":10,"completion_tokens":4}})
}

async fn run_phase(daemon: &Arc<Daemon>, session_id: &str, text: &str) {
    let previous_run = daemon
        .with_reader(|store| Ok(store.last_run(session_id)?.map(|(run, _)| run)))
        .unwrap();
    daemon
        .handle(Request::SendMessage {
            session_id: session_id.into(),
            content: text.into(),
            mode: formless_protocol::SendMode::Send,
            client_msg_id: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let state = daemon
                .with_reader(|store| store.last_run(session_id))
                .unwrap();
            if state.is_some_and(|(run, status)| {
                previous_run.as_deref() != Some(run.as_str()) && status == "completed"
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("mock-provider Run did not complete");
}

#[tokio::test(flavor = "multi_thread")]
async fn frozen_run_provider_override_survives_explicit_session_model_selection() {
    let env = crate::credential_env::EnvGuard::isolated();
    env.set("FORMLESS_API_KEY_ALTERNATE", "frozen-provider-fixture-key");
    let root = Fixture(
        std::env::temp_dir().join(format!("fl-frozen-model-provider-{}", uuid::Uuid::new_v4())),
    );
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let mut config = Config::default();
    let mut alternate = config.provider.clone();
    alternate.base_url = "http://127.0.0.1:41234".into();
    config.providers.insert("alternate".into(), alternate);
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let session_id = daemon
        .with_store(|store| store.create_session(None))
        .unwrap()
        .id;
    let run_provider_override = "alternate";
    let before = daemon
        .target_resolved(
            &config,
            &session_id,
            Some("answer-model-a"),
            Some("answer-model-a"),
            Some(run_provider_override),
        )
        .await
        .unwrap();
    daemon
        .handle(Request::SetSessionModel {
            id: session_id.clone(),
            model: Some("answer-model-b".into()),
            reasoning_effort: None,
        })
        .await
        .unwrap();
    let after = daemon
        .target_resolved(
            &config,
            &session_id,
            Some("answer-model-a"),
            Some("answer-model-a"),
            Some(run_provider_override),
        )
        .await
        .unwrap();

    assert_eq!(before.provider.name(), "alternate");
    assert_eq!(after.provider.name(), "alternate");
    assert_eq!(before.model, "answer-model-a");
    assert_eq!(after.model, "answer-model-a");
    assert_eq!(
        before.provider.settings().base_url,
        after.provider.settings().base_url
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn model_blame_metrics_and_signal_rpcs_read_active_and_expired_state() {
    let root =
        Fixture(std::env::temp_dir().join(format!("fl-model-blame-read-{}", uuid::Uuid::new_v4())));
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    Config::default().save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let session_id = daemon
        .with_store(|store| store.create_session(None))
        .unwrap()
        .id;
    let mut tools = Vec::new();
    for index in 0..3 {
        let name = format!("model_blame_read_tool_{index}");
        let (result, ok) = daemon
            .call_tool_direct_outcome(
                &session_id,
                "create_tool",
                json!({
                    "name": name,
                    "description": "local model-blame read-only regression fixture",
                    "input_schema": {"type":"object"},
                    "output_schema": {"type":"object","required":["ok"]},
                    "implementation_js": "function run(args) { return {ok:true}; }",
                    "capabilities": []
                }),
            )
            .await;
        assert!(ok && result.contains("created"), "{result}");
        let tool = daemon
            .with_reader(|store| {
                Ok(store
                    .get_tool_by_name(&name)?
                    .map(|(tool, _)| (tool.id, tool.current_version)))
            })
            .unwrap()
            .unwrap();
        tools.push(tool);
    }

    let model_a = formless_protocol::ModelIdentityInfo {
        provider: "mock".into(),
        role: Some("primary".into()),
        model: "model-a".into(),
    };
    let model_b = formless_protocol::ModelIdentityInfo {
        provider: "mock".into(),
        role: Some("primary".into()),
        model: "model-b".into(),
    };
    let signal_id = daemon
        .with_store(|store| {
            assert_eq!(
                store.record_session_model_identity(&session_id, &model_a)?,
                0
            );
            for (tool_id, version) in &tools {
                let attribution = crate::storage::InvocationAttribution {
                    provider: Some("mock".into()),
                    role: Some("primary".into()),
                    requested_model: Some("model-a".into()),
                    used_model: Some("model-a".into()),
                    model_change_id: Some(0),
                };
                for _ in 0..3 {
                    store.record_invocation_with_attribution(
                        tool_id,
                        *version,
                        Some(&session_id),
                        None,
                        None,
                        "success",
                        "",
                        "{}",
                        "",
                        "",
                        1,
                        20,
                        Some(&attribution),
                    )?;
                }
            }
            assert_eq!(
                store.record_session_model_identity(&session_id, &model_b)?,
                1
            );
            for (tool_index, (tool_id, version)) in tools.iter().enumerate() {
                let attribution = crate::storage::InvocationAttribution {
                    provider: Some("mock".into()),
                    role: Some("primary".into()),
                    requested_model: Some("model-b".into()),
                    used_model: Some("model-b".into()),
                    model_change_id: Some(1),
                };
                for _ in 0..3 {
                    store.record_invocation_with_attribution(
                        tool_id,
                        *version,
                        Some(&session_id),
                        None,
                        None,
                        "failure",
                        "validation",
                        "{}",
                        "",
                        "",
                        1,
                        20,
                        Some(&attribution),
                    )?;
                }
                if tool_index == 0 {
                    assert!(store
                        .model_blame_hold_for_tool(tool_id, 3, 3, 0.9)?
                        .is_some());
                }
            }
            Ok(store
                .maybe_create_model_blame_signal(&session_id, 1)?
                .expect("three-tool model-change signal")
                .signal_id)
        })
        .unwrap();

    let metrics: Value = daemon
        .handle(Request::ListToolMetrics { since: None })
        .await
        .unwrap();
    let held = metrics
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["tool_id"] == tools[0].0)
        .unwrap();
    assert!(held["model_blame_hold"]["reason"]
        .as_str()
        .unwrap()
        .contains("Cross-Tool signal"));
    assert_eq!(held["model_blame_signal"]["signal_id"], signal_id);
    let active: Value = daemon
        .handle(Request::GetModelBlameSignal {
            session_id: session_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(active["signal_id"], signal_id);

    daemon
        .with_store(|store| store.age_model_blame_signal_for_test(&signal_id))
        .unwrap();
    let expired: Value = daemon
        .handle(Request::GetModelBlameSignal {
            session_id: session_id.clone(),
        })
        .await
        .unwrap();
    assert!(expired.is_null());
    let expired_metrics: Value = daemon
        .handle(Request::ListToolMetrics { since: None })
        .await
        .unwrap();
    let expired_row = expired_metrics
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["tool_id"] == tools[0].0)
        .unwrap();
    assert!(expired_row["model_blame_signal"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn serving_model_attribution_creates_cross_tool_signal_and_suppresses_candidates() {
    let env = crate::credential_env::EnvGuard::isolated();
    env.set("FORMLESS_API_KEY", "model-blame-fixture-key");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    let mock = Arc::new(MockProvider {
        calls: AtomicUsize::new(0),
        responses: AtomicUsize::new(0),
        phase: AtomicUsize::new(0),
        requested_models: Mutex::new(Vec::new()),
    });
    let handler = mock.clone();
    let app = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let mock = handler.clone();
            async move {
                mock.calls.fetch_add(1, Ordering::SeqCst);
                let phase = mock.phase.load(Ordering::SeqCst);
                let requested_model = body["model"].as_str().unwrap_or("unknown").to_string();
                mock.requested_models
                    .lock()
                    .unwrap()
                    .push(requested_model.clone());
                if phase != 0 && requested_model == "answer-model-a" {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        "fixture primary unavailable",
                    )
                        .into_response();
                }
                let response_index = mock.responses.fetch_add(1, Ordering::SeqCst);
                if response_index % 2 == 1 {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                let model = match requested_model.as_str() {
                    "answer-model-a" | "stable-a <QA> & Co" => "stable-a <QA> & Co",
                    "answer-model-b" => "fallback-b <QA> & Co",
                    other => other,
                };
                let value = if phase == 2 {
                    response(model, None)
                } else if response_index % 2 == 0 {
                    let fail = phase != 0;
                    let calls = (0..9)
                        .map(|index| {
                            let tool_index = index % 3;
                            json!({
                                "index": index,
                                "id": format!("model-blame-{phase}-{index}"),
                                "type": "function",
                                "function": {
                                    "name": format!("model_blame_tool_{tool_index}"),
                                    "arguments": if fail { "{\"fail\":true}" } else { "{}" },
                                }
                            })
                        })
                        .collect();
                    response(model, Some(calls))
                } else {
                    response(model, None)
                };
                if body["stream"] == true {
                    let events = [value.to_string(), "[DONE]".into()]
                        .into_iter()
                        .map(|data| {
                            Ok::<_, std::convert::Infallible>(
                                axum::response::sse::Event::default().data(data),
                            )
                        });
                    axum::response::Sse::new(futures_util::stream::iter(events)).into_response()
                } else {
                    axum::Json(value).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root =
        Fixture(std::env::temp_dir().join(format!("fl-model-blame-{}", uuid::Uuid::new_v4())));
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let mut config = Config::default();
    config.provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    config.provider.model = "answer-model-a".into();
    config.provider.fallback_models = vec!["answer-model-b".into()];
    config.provider.max_retries = 0;
    config.naming.enabled = false;
    config.skills.auto_create = false;
    config.tools.approval_summaries = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let session_id = daemon
        .with_store(|store| store.create_session(None))
        .unwrap()
        .id;
    let mut tool_ids = Vec::new();
    for index in 0..3 {
        let (result, ok) = daemon
            .call_tool_direct_outcome(
                &session_id,
                "create_tool",
                json!({
                    "name": format!("model_blame_tool_{index}"),
                    "description": "local model-blame regression fixture",
                    "input_schema": {"type":"object"},
                    "output_schema": {"type":"object","required":["ok"]},
                    "implementation_js": "function run(args) { return args.fail ? {bad:true} : {ok:true}; }",
                    "capabilities": []
                }),
            )
            .await;
        assert!(ok && result.contains("created"), "{result}");
        let id = daemon
            .with_reader(|store| {
                Ok(store
                    .get_tool_by_name(&format!("model_blame_tool_{index}"))?
                    .map(|(tool, _)| tool.id))
            })
            .unwrap()
            .unwrap();
        tool_ids.push(id);
    }
    let server = Server(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap()
    }));

    run_phase(&daemon, &session_id, "phase a").await;
    mock.phase.store(1, Ordering::SeqCst);
    run_phase(&daemon, &session_id, "phase b").await;

    let slices = daemon
        .with_reader(|store| {
            tool_ids
                .iter()
                .map(|id| store.tool_model_quality(id, None, None))
                .collect::<Result<Vec<_>>>()
        })
        .unwrap();
    for tool_slices in slices {
        let old = tool_slices
            .iter()
            .find(|slice| slice.model_used.as_deref() == Some("stable-a <QA> & Co"))
            .unwrap();
        let new = tool_slices
            .iter()
            .find(|slice| slice.model_used.as_deref() == Some("fallback-b <QA> & Co"))
            .unwrap_or_else(|| {
                panic!(
                    "missing fallback model slice: {:?}",
                    tool_slices
                        .iter()
                        .map(|slice| slice.model_used.as_deref())
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!((old.success, old.failure), (3, 0));
        assert_eq!((new.success, new.failure), (0, 3));
        assert!(old.provider.is_some());
        assert_eq!(old.provider, new.provider);
        assert_eq!(old.role, new.role);
    }
    let signal = daemon
        .with_reader(|store| store.model_blame_signal(&session_id))
        .unwrap()
        .expect("cross-Tool model-change signal");
    assert_eq!(signal.affected_tools.len(), 3);
    assert_eq!(signal.previous.model, "stable-a <QA> & Co");
    assert_eq!(signal.current.model, "fallback-b <QA> & Co");
    let message_models = daemon
        .with_reader(|store| Ok(store.list_messages(&session_id)?))
        .unwrap()
        .into_iter()
        .filter_map(|message| message.meta)
        .filter_map(|meta| serde_json::from_str::<Value>(&meta).ok())
        .filter_map(|meta| {
            let served = meta.get("model")?;
            Some((
                served["name"].as_str()?.to_string(),
                served["via"].as_str()?.to_string(),
            ))
        })
        .collect::<Vec<_>>();
    assert!(message_models.contains(&("stable-a <QA> & Co".into(), "provider".into())));
    assert!(message_models.contains(&("fallback-b <QA> & Co".into(), "fallback".into())));
    let metrics: Value = daemon
        .handle(Request::ListToolMetrics { since: None })
        .await
        .unwrap();
    let metric_row = metrics
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["tool_id"] == tool_ids[0])
        .unwrap();
    assert_eq!(metric_row["model_metrics"].as_array().unwrap().len(), 2);
    assert!(!metric_row["model_blame_signal"].is_null());
    assert!(!metric_row["model_blame_hold"].is_null());
    assert!(daemon
        .with_reader(|store| store.model_blame_hold_for_tool(&tool_ids[0], 20, 20, 0.9))
        .unwrap()
        .unwrap()
        .reason
        .contains("Cross-Tool signal"));
    assert_eq!(mock.calls.load(Ordering::SeqCst), 6);
    daemon
        .clone()
        .run_optimiser_now(Some(tool_ids[0].clone()))
        .await;
    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        6,
        "candidate generation was suppressed before provider contact"
    );
    daemon
        .handle(Request::RevertModelBlameSignal {
            session_id: session_id.clone(),
            signal_id: signal.signal_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        daemon
            .with_reader(|store| store.get_session(&session_id))
            .unwrap()
            .unwrap()
            .model
            .as_deref(),
        Some("answer-model-a")
    );
    assert_eq!(
        daemon
            .with_reader(|store| store.session_model_provider(&session_id))
            .unwrap()
            .as_deref(),
        Some("default")
    );
    mock.phase.store(2, Ordering::SeqCst);
    run_phase(&daemon, &session_id, "after actual-model revert").await;
    assert!(mock
        .requested_models
        .lock()
        .unwrap()
        .iter()
        .any(|model| model == "answer-model-a"));
    daemon
        .handle(Request::SetSessionModel {
            id: session_id.clone(),
            model: Some("answer-model-a".into()),
            reasoning_effort: None,
        })
        .await
        .unwrap();
    assert_eq!(
        daemon
            .with_reader(|store| store.session_model_provider(&session_id))
            .unwrap(),
        None,
        "explicit selection clears the provider override restored by a real revert"
    );
    drop(server);
}

#[tokio::test(flavor = "multi_thread")]
async fn run_script_nested_invocations_inherit_the_calling_model_identity() {
    let env = crate::credential_env::EnvGuard::isolated();
    env.set("FORMLESS_API_KEY", "model-blame-script-fixture-key");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    let responses = Arc::new(AtomicUsize::new(0));
    let handler = responses.clone();
    let app = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(move |_body: axum::Json<Value>| {
            let responses = handler.clone();
            async move {
                let value = if responses.fetch_add(1, Ordering::SeqCst) == 0 {
                    response(
                        "script-actual-model",
                        Some(vec![json!({
                            "index": 0,
                            "id": "script-call",
                            "type": "function",
                            "function": {
                                "name": "run_script",
                                "arguments": json!({
                                    "code": "return await tools.script_helper({});",
                                    "uses": ["script_helper"],
                                    "input": {}
                                }).to_string()
                            }
                        })]),
                    )
                } else {
                    response("script-actual-model", None)
                };
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(format!(
                        "data: {value}\n\ndata: [DONE]\n\n"
                    )))
                    .unwrap()
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = Server(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap()
    }));
    let root = Fixture(
        std::env::temp_dir().join(format!("fl-model-blame-script-{}", uuid::Uuid::new_v4())),
    );
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let mut config = Config::default();
    config.provider.base_url = base;
    config.provider.model = "requested-script-model".into();
    config.provider.fallback_models.clear();
    config.provider.max_retries = 0;
    config.naming.enabled = false;
    config.skills.auto_create = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let session_id = daemon
        .with_store(|store| store.create_session(None))
        .unwrap()
        .id;
    let (created, ok) = daemon
        .call_tool_direct_outcome(
            &session_id,
            "create_tool",
            json!({
                "name": "script_helper",
                "description": "script attribution fixture",
                "input_schema": {"type":"object"},
                "output_schema": {"type":"object","required":["ok"]},
                "implementation_js": "function run() { return {ok:true}; }",
                "capabilities": []
            }),
        )
        .await;
    assert!(ok && created.contains("created"), "{created}");
    run_phase(&daemon, &session_id, "run a script").await;
    let tool_id = daemon
        .with_reader(|store| {
            Ok(store
                .get_tool_by_name("script_helper")?
                .map(|(tool, _)| tool.id))
        })
        .unwrap()
        .unwrap();
    let slices = daemon
        .with_reader(|store| store.tool_model_quality(&tool_id, None, None))
        .unwrap();
    assert_eq!(slices.len(), 1, "{slices:?}");
    assert_eq!(slices[0].provider.as_deref(), Some("default"));
    assert_eq!(slices[0].model_used.as_deref(), Some("script-actual-model"));
    assert_eq!(slices[0].sample_count, 1);
    drop(server);
}

#[tokio::test(flavor = "multi_thread")]
async fn abandoned_pending_failure_is_excluded_before_model_blame_evaluation() {
    let root = Fixture(
        std::env::temp_dir().join(format!("fl-model-blame-abandoned-{}", uuid::Uuid::new_v4())),
    );
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.skills.auto_create = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let session_id = daemon
        .with_store(|store| store.create_session(None))
        .unwrap()
        .id;
    let mut tools = Vec::new();
    for index in 0..3 {
        let name = format!("abandoned_model_blame_{index}");
        let implementation_js = if index == 2 {
            "async function run(args) { await sleep(100); if (args.fail === true) { throw new Error('fixture failure'); } return {ok:true}; }"
        } else {
            "function run() { return {ok:true}; }"
        };
        let (created, ok) = daemon
            .call_tool_direct_outcome(
                &session_id,
                "create_tool",
                json!({
                    "name": name,
                    "description": "abandoned invocation fixture",
                    "input_schema": {"type":"object"},
                    "output_schema": {"type":"object","required":["ok"]},
                    "implementation_js": implementation_js,
                    "capabilities": []
                }),
            )
            .await;
        assert!(ok && created.contains("created"), "{created}");
        let tool = daemon
            .with_reader(|store| {
                Ok(store
                    .get_tool_by_name(&name)?
                    .map(|(tool, _)| (tool.id, tool.current_version, name.clone())))
            })
            .unwrap()
            .unwrap();
        tools.push(tool);
    }
    let model_a = formless_protocol::ModelIdentityInfo {
        provider: "mock".into(),
        role: Some("primary".into()),
        model: "model-a".into(),
    };
    let model_b = formless_protocol::ModelIdentityInfo {
        provider: "mock".into(),
        role: Some("primary".into()),
        model: "model-b".into(),
    };
    let attribution = |model: &str, change_id| crate::storage::InvocationAttribution {
        provider: Some("mock".into()),
        role: Some("primary".into()),
        requested_model: Some(model.into()),
        used_model: Some(model.into()),
        model_change_id: Some(change_id),
    };
    let change_b = daemon
        .with_store(|store| {
            let change_a = store.record_session_model_identity(&session_id, &model_a)?;
            for (tool_id, version, _) in &tools {
                for _ in 0..3 {
                    store.record_invocation_with_attribution(
                        tool_id,
                        *version,
                        Some(&session_id),
                        None,
                        None,
                        "success",
                        "",
                        "{}",
                        "{}",
                        "",
                        1,
                        20,
                        Some(&attribution("model-a", change_a)),
                    )?;
                }
            }
            let change_b = store.record_session_model_identity(&session_id, &model_b)?;
            for (index, (tool_id, version, _)) in tools.iter().enumerate() {
                let failures = if index == 2 { 2 } else { 3 };
                for _ in 0..failures {
                    store.record_invocation_with_attribution(
                        tool_id,
                        *version,
                        Some(&session_id),
                        None,
                        None,
                        "failure",
                        "",
                        "{}",
                        "",
                        "fixture failure",
                        1,
                        20,
                        Some(&attribution("model-b", change_b)),
                    )?;
                }
            }
            Ok(change_b)
        })
        .unwrap();
    let (tool_id, _, name) = &tools[2];
    let result = daemon
        .clone()
        .execute_tool_at(
            session_id.clone(),
            "abandoned-pending-run".into(),
            name.clone(),
            json!({"fail": true}),
            0,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            CancellationToken::new(),
            daemon.config().unwrap(),
            true,
            0,
            None,
            Some(attribution("model-b", change_b)),
            Some(Arc::new(AtomicBool::new(true))),
            None,
        )
        .await;
    assert!(result.is_err());
    let (signal, metrics) = daemon
        .with_reader(|store| {
            Ok((
                store.model_blame_signal(&session_id)?,
                store.tool_model_quality(tool_id, None, None)?,
            ))
        })
        .unwrap();
    assert!(signal.is_none());
    let model_b = metrics
        .iter()
        .find(|slice| slice.model_used.as_deref() == Some("model-b"))
        .unwrap();
    assert_eq!(model_b.sample_count, 2);

    let handle = uuid::Uuid::new_v4().to_string();
    let run_id = "selection-pending-run".to_string();
    let entry = Arc::new(PendingEntry {
        progress: Arc::new(Default::default()),
        _pipeline: StdMutex::new(None),
        routing_task: None,
        taint_scope: daemon.taint_scope(&session_id, &run_id),
        tool_name: name.clone(),
        run_id: run_id.clone(),
        started_ms: epoch_ms(),
        session_id: session_id.clone(),
        result: StdMutex::new(None),
        delivered: AtomicBool::new(false),
        abandoned: Arc::new(AtomicBool::new(false)),
        selection_changed: Arc::new(AtomicBool::new(false)),
        stalled_noted: AtomicBool::new(false),
        activity: Arc::new(std::sync::atomic::AtomicU64::new(epoch_ms())),
        notify: tokio::sync::Notify::new(),
        cancel: CancellationToken::new(),
        order: 0,
    });
    daemon
        .pending
        .lock()
        .unwrap()
        .insert(handle.clone(), entry.clone());
    let running = {
        let daemon = daemon.clone();
        let name = name.clone();
        let selection_changed = entry.selection_changed.clone();
        let session_id = session_id.clone();
        let cfg = daemon.config().unwrap();
        tokio::spawn(async move {
            daemon
                .execute_tool_at(
                    session_id,
                    run_id,
                    name,
                    json!({"fail": true}),
                    0,
                    None,
                    Arc::new(AtomicBool::new(false)),
                    None,
                    CancellationToken::new(),
                    cfg,
                    true,
                    0,
                    Some(Arc::new(Default::default())),
                    Some(attribution("model-b", change_b)),
                    None,
                    Some(selection_changed),
                )
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    daemon
        .with_store(|store| store.set_session_model(&session_id, Some("model-c".into()), None))
        .unwrap();
    daemon.mark_pending_model_selection_stale(&session_id);
    assert!(entry.selection_changed.load(Ordering::SeqCst));
    assert!(running.await.unwrap().is_err());
    daemon.pending.lock().unwrap().remove(&handle);

    let (signal, metrics) = daemon
        .with_reader(|store| {
            Ok((
                store.model_blame_signal(&session_id)?,
                store.tool_model_quality(tool_id, None, None)?,
            ))
        })
        .unwrap();
    assert!(signal.is_none());
    let model_b = metrics
        .iter()
        .find(|slice| slice.model_used.as_deref() == Some("model-b"))
        .unwrap();
    assert_eq!(model_b.sample_count, 3);
}
