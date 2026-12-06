//! Run-level outcomes (SPEC §8.7).

use formless_core::runs::{is_correction, summarize};
use formless_core::Store;

#[test]
fn corrections_are_recognised_narrowly() {
    for t in [
        "That's wrong, use the other file",
        "no, that is the old one",
        "It didn't work",
        "Not what I asked",
        "Wrong. Try again",
        "wrong",
    ] {
        assert!(is_correction(t), "{t}");
    }
    for t in [
        "Thanks! Now do the same for March",
        "Is that wrong?",
        "Explain why the wrong value appears",
        // Praise and whole words (#831).
        "No, that was perfect, thanks!",
        "You didn't need to do that!",
        "Wrongdoing at the plant: summarise this",
    ] {
        assert!(!is_correction(t), "{t}");
    }
}

#[test]
fn run_metrics_record_steps_tokens_and_followups() {
    let store = Store::open_in_memory().unwrap();
    let s = store.create_session(None).unwrap().id;
    let r1 = store.create_run(&s).unwrap();
    store.bump_run_steps(&r1).unwrap();
    store.bump_run_steps(&r1).unwrap();
    store
        .record_usage(
            &s,
            &r1,
            "m",
            &formless_core::provider::Usage {
                prompt_tokens: 100,
                completion_tokens: 20,
                ..Default::default()
            },
        )
        .unwrap();
    store.set_run_status(&r1, "completed").unwrap();
    // The user corrects it: the Run missed its goal.
    store.mark_last_run_followup(&s, "corrected").unwrap();
    store.mark_last_run_followup(&s, "edited").unwrap();
    let r2 = store.create_run(&s).unwrap();
    store.set_run_status(&r2, "completed").unwrap();
    let r3 = store.create_run(&s).unwrap();
    store.set_run_status(&r3, "interrupted").unwrap();
    let _running = store.create_run(&s).unwrap();

    let runs = store.run_metrics(10).unwrap();
    // One Session's Runs only (for the TUI's answer footers).
    let other = store.create_session(None).unwrap().id;
    store.create_run(&other).unwrap();
    assert_eq!(store.run_metrics_for(Some(&s), 10, None).unwrap().len(), 4);
    assert_eq!(
        store.run_metrics_for(Some(&other), 10, None).unwrap().len(),
        1
    );
    // The Sessions list's summary: count, last user message, last Run.
    store.append_message(&s, "user", "first ask").unwrap();
    store
        .append_message(&s, "user", "\n  latest ask, which goes on\nand on")
        .unwrap();
    let listed = store.list_sessions().unwrap();
    let row = listed.iter().find(|x| x.id == s).unwrap();
    assert_eq!(row.preview.as_deref(), Some("latest ask, which goes on"));
    assert!(row.message_count >= 2);
    assert_eq!(row.last_run_status.as_deref(), Some("running"));
    // Pinned Sessions list first, even when older.
    let pinned = store.set_session_pinned(&other, true).unwrap().unwrap();
    assert!(pinned.pinned);
    let newest = store.create_session(None).unwrap().id;
    let order: Vec<String> = store
        .list_sessions()
        .unwrap()
        .into_iter()
        .map(|x| x.id)
        .collect();
    assert_eq!(order[0], other);
    assert_eq!(order[1], newest);
    // Archived Sessions list last (clients hide them by default) and
    // stay searchable.
    let a = store.set_session_archived(&s, true).unwrap().unwrap();
    assert!(a.archived);
    let listed = store.list_sessions().unwrap();
    assert_eq!(listed.last().unwrap().id, s);
    assert!(!store.search_sessions("latest ask", 10).unwrap().is_empty());
    // Tags are normalised: no `#`, lowercase, unique, sorted.
    let t = store
        .set_session_tags(
            &other,
            &["#Work".into(), "client-a".into(), "work".into(), " ".into()],
        )
        .unwrap()
        .unwrap();
    assert_eq!(t.tags, ["client-a", "work"]);
    let listed = store.list_sessions().unwrap();
    assert_eq!(
        listed.iter().find(|x| x.id == other).unwrap().tags,
        ["client-a", "work"]
    );
    let first = runs.iter().find(|r| r.run_id == r1).unwrap();
    assert_eq!(
        (
            first.steps,
            first.prompt_tokens,
            first.completion_tokens,
            first.outcome.as_str(),
            first.status.as_str()
        ),
        (2, 100, 20, "corrected", "completed"),
        "the first follow-up wins"
    );
    let sum = summarize(&runs);
    assert_eq!(sum.runs, 3, "running Runs are left out");
    assert!((sum.completed - 1.0 / 3.0).abs() < 1e-9);
    assert!((sum.corrected - 1.0 / 3.0).abs() < 1e-9);
    assert!((sum.interrupted - 1.0 / 3.0).abs() < 1e-9);
    assert!((sum.avg_tokens - 40.0).abs() < 1e-9);
}

#[test]
fn builtin_outcomes_and_stats() {
    use formless_core::daemon::builtin_outcome;
    assert_eq!(
        builtin_outcome(
            "create_tool",
            "error: create_tool failed: syntax check failed: x"
        ),
        (false, "syntax")
    );
    assert_eq!(
        builtin_outcome(
            "create_tool",
            "error: create_tool failed: smoke test failed: y"
        ),
        (false, "smoke")
    );
    assert_eq!(
        builtin_outcome("find_tools", r#"{"tools":[],"note":"No matching Tool"}"#),
        (true, "empty")
    );
    assert_eq!(
        builtin_outcome("find_tools", r#"{"tools":[{"name":"a"}]}"#),
        (true, "")
    );
    assert_eq!(
        builtin_outcome("test_tool", r#"{"ok":false,"stage":"run"}"#),
        (false, "test-failed")
    );

    let store = Store::open_in_memory().unwrap();
    store
        .record_builtin_call("find_tools", "s", "r1", true, "empty", 4)
        .unwrap();
    store
        .record_builtin_call("find_tools", "s", "r1", true, "", 6)
        .unwrap();
    store
        .record_builtin_call("create_tool", "s", "r1", false, "syntax", 10)
        .unwrap();
    store
        .record_builtin_call("create_tool", "s", "r1", true, "near-duplicate", 30)
        .unwrap();
    assert!(store.run_had_empty_find("r1").unwrap());
    assert!(!store.run_had_empty_find("r2").unwrap());
    let stats = store.builtin_stats(None).unwrap();
    let create = stats.iter().find(|s| s.name == "create_tool").unwrap();
    assert_eq!((create.calls, create.failures), (2, 1));
    assert_eq!(create.kinds.get("near-duplicate"), Some(&1));
    assert!((create.avg_ms - 20.0).abs() < 1e-9);
    let find = stats.iter().find(|s| s.name == "find_tools").unwrap();
    assert_eq!(
        (find.calls, find.failures, find.kinds.get("empty")),
        (2, 0, Some(&1))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn built_in_calls_are_recorded_without_payloads() {
    use std::sync::Arc;
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-bic-{short}"));
    let paths = formless_core::Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-bic-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let s = store.create_session(None).unwrap().id;
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    daemon
        .call_tool_direct(
            &s,
            "find_tools",
            serde_json::json!({"query": "zebra telescope"}),
        )
        .await;
    let stats = daemon
        .handle(formless_protocol::Request::ListBuiltinStats { since: None })
        .await
        .unwrap();
    assert_eq!(stats[0]["name"], "find_tools");
    assert_eq!(stats[0]["kinds"]["empty"], 1);
}

#[test]
fn cost_per_success_counts_attributed_tokens_and_time() {
    let store = Store::open_in_memory().unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let (t, v) = store
        .create_tool_version(
            "echo",
            "d",
            "{}",
            "{}",
            "function run(i){return i;}",
            &caps,
            64,
            "agent",
        )
        .unwrap();
    let s = store.create_session(None).unwrap().id;
    let run = store.create_run(&s).unwrap();
    let since = "2000-01-01T00:00:00+00:00";
    let mut ids = Vec::new();
    for (status, ms) in [("success", 100), ("failure", 300), ("success", 200)] {
        ids.push(
            store
                .record_invocation(
                    &t.id,
                    v,
                    Some(&s),
                    Some(&run),
                    None,
                    status,
                    "",
                    "{}",
                    "",
                    "",
                    ms,
                    100,
                )
                .unwrap(),
        );
    }
    // A step of 900 tokens that made 3 calls; one Tool also spent 60 itself.
    store.attribute_step_tokens(&run, since, 900, 3).unwrap();
    store.add_invocation_tokens(&ids[0], 60).unwrap();
    let m = store.tool_metrics(&t.id, None).unwrap();
    assert_eq!(m.success, 2);
    assert_eq!(m.ms_per_success, Some(300.0), "600ms over 2 successes");
    assert_eq!(
        m.tokens_per_success,
        Some(480.0),
        "960 tokens over 2 successes"
    );
    // The Tool's own model use, per call (SPEC §10.4): only the llm/agent
    // spend, over all 3 calls, priced while every model had a price.
    assert_eq!(m.model_tokens_per_call, None, "no model use yet");
    store
        .add_invocation_model_use(&ids[0], 600, Some(0.003))
        .unwrap();
    store
        .add_invocation_model_use(&ids[1], 300, Some(0.0015))
        .unwrap();
    let m = store.tool_metrics(&t.id, None).unwrap();
    assert_eq!(m.model_tokens_per_call, Some(300.0));
    assert!((m.model_cost_per_call.unwrap() - 0.0015).abs() < 1e-12);
    store.add_invocation_model_use(&ids[2], 300, None).unwrap();
    let m = store.tool_metrics(&t.id, None).unwrap();
    assert_eq!(m.model_tokens_per_call, Some(400.0));
    assert_eq!(m.model_cost_per_call, None, "an unpriced model: no total");
}

#[test]
fn repeated_error_context_uses_only_the_preceding_resumed_run_in_this_session() {
    let st = Store::open_in_memory().unwrap();
    let session = st.create_session(None).unwrap().id;
    let old = st.create_run(&session).unwrap();
    st.set_run_error(&old, "provider error: 400 unknown parameter")
        .unwrap();
    st.set_run_status(&old, "paused").unwrap();
    let current = st.create_run(&session).unwrap();
    assert_eq!(
        st.previous_resumed_run_error(&session, &current).unwrap(),
        None
    );
    st.set_run_status(&old, "resumed").unwrap();
    assert_eq!(
        st.previous_resumed_run_error(&session, &current)
            .unwrap()
            .as_deref(),
        Some("provider error: 400 unknown parameter")
    );
    let other = st.create_session(None).unwrap().id;
    let peer = st.create_run(&other).unwrap();
    st.set_run_error(&peer, "wrong session").unwrap();
    st.set_run_status(&peer, "resumed").unwrap();
    // Later rows cannot become the predecessor of an existing Run.
    let future = st.create_run(&session).unwrap();
    st.set_run_error(&future, "future error").unwrap();
    st.set_run_status(&future, "resumed").unwrap();
    assert_eq!(
        st.previous_resumed_run_error(&session, &current)
            .unwrap()
            .as_deref(),
        Some("provider error: 400 unknown parameter")
    );
    st.set_run_status(&current, "completed").unwrap();
    assert_eq!(
        st.previous_resumed_run_error(&session, &future).unwrap(),
        None
    );
    assert_eq!(
        st.previous_resumed_run_error(&other, &current).unwrap(),
        None
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn session_usage_totals_and_priced_cost() {
    use formless_core::config::ModelPrice;
    use formless_protocol::Request;
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-usage-{short}"));
    let paths = formless_core::Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-usage-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    let mut cfg = formless_core::Config::default();
    cfg.provider.prices.insert(
        "m".into(),
        ModelPrice {
            input: 2.0,
            output: 8.0,
            cached_input: Some(0.5),
            ..Default::default()
        },
    );
    cfg.save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let s = store.create_session(None).unwrap().id;
    let usage = |p, c, cached| formless_core::provider::Usage {
        prompt_tokens: p,
        completion_tokens: c,
        cached_tokens: cached,
        ..Default::default()
    };
    let r1 = store.create_run(&s).unwrap();
    store.bump_run_steps(&r1).unwrap();
    store
        .record_usage(&s, &r1, "m", &usage(1_000_000, 0, 0))
        .unwrap();
    store.set_run_status(&r1, "completed").unwrap();
    let r2 = store.create_run(&s).unwrap();
    store.bump_run_steps(&r2).unwrap();
    store.bump_run_steps(&r2).unwrap();
    store
        .record_usage(&s, &r2, "m", &usage(1_000_000, 500_000, 600_000))
        .unwrap();
    let daemon = std::sync::Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let r = daemon
        .handle(Request::SessionUsage {
            session_id: s.clone(),
        })
        .await
        .unwrap();
    assert_eq!(r["runs"], 2);
    assert_eq!(r["last_run"]["steps"], 2);
    // r2: 0.4M fresh × $2 + 0.6M cached × $0.5 + 0.5M out × $8 = 0.8 + 0.3 + 4.0
    assert!(
        (r["last_run"]["cost"].as_f64().unwrap() - 5.1).abs() < 1e-9,
        "{r}"
    );
    assert_eq!(r["total"]["prompt_tokens"], 2_000_000);
    assert!((r["total"]["cost"].as_f64().unwrap() - 7.1).abs() < 1e-9);
    // A model without a price: no cost guess.
    store
        .record_usage(&s, &r2, "unpriced", &usage(10, 10, 0))
        .unwrap();
    let r = daemon
        .handle(Request::SessionUsage {
            session_id: s.clone(),
        })
        .await
        .unwrap();
    assert!(r["total"]["cost"].is_null());
    // A provider-reported cost (OpenRouter `usage.cost`) prices a model
    // with no `prices` entry, and wins over the table for one with.
    let r3 = store.create_run(&s).unwrap();
    store
        .record_usage(
            &s,
            &r3,
            "unpriced",
            &formless_core::provider::Usage {
                cost: Some(0.25),
                ..usage(10, 10, 0)
            },
        )
        .unwrap();
    store
        .record_usage(
            &s,
            &r3,
            "m",
            &formless_core::provider::Usage {
                cost: Some(0.5),
                ..usage(1_000_000, 0, 0)
            },
        )
        .unwrap();
    let r = daemon
        .handle(Request::SessionUsage { session_id: s })
        .await
        .unwrap();
    assert!(
        (r["last_run"]["cost"].as_f64().unwrap() - 0.75).abs() < 1e-9,
        "{r}"
    );
    // The earlier unpriced request reported nothing: the total stays unknown.
    assert!(r["total"]["cost"].is_null());
}

#[tokio::test]
async fn session_usage_counts_runs_outside_the_global_metrics_window() {
    use formless_protocol::Request;
    let root = std::env::temp_dir().join(format!("fl-usage-count-{}", uuid::Uuid::new_v4()));
    let paths = formless_core::Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
    let mut cfg = formless_core::Config::default();
    cfg.naming.enabled = false;
    cfg.provider.base_url = "http://127.0.0.1:9/v1".into();
    cfg.provider.model = "unused".into();
    cfg.save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let session = store.create_session(None).unwrap().id;
    let other = store.create_session(None).unwrap().id;
    let conn = rusqlite::Connection::open(paths.db_file()).unwrap();
    conn.execute(
        "INSERT INTO runs (id, session_id, status, created_at, updated_at) VALUES
         ('old', ?1, 'completed', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
         ('other', ?2, 'completed', '2026-02-01T00:00:00Z', '2026-02-01T00:00:00Z'),
         ('new', ?1, 'completed', '2026-03-01T00:00:00Z', '2026-03-01T00:00:00Z')",
        [&session, &other],
    )
    .unwrap();
    let daemon = std::sync::Arc::new(formless_core::daemon::Daemon::new(paths).unwrap());
    let first = daemon
        .handle(Request::SessionUsage {
            session_id: session.clone(),
        })
        .await
        .unwrap();
    assert_eq!(first["runs"], 2);

    // With 100,001 newer Runs in another Session, the former profile-wide
    // 100,000-row metrics window excluded the older Run in this Session.
    conn.execute(
        "WITH RECURSIVE ids(n) AS (
             VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<100000
         )
         INSERT INTO runs (id, session_id, status, created_at, updated_at)
         SELECT 'other-' || n, ?1, 'completed', '2026-02-01T00:00:00Z', '2026-02-01T00:00:00Z'
         FROM ids",
        [&other],
    )
    .unwrap();
    let after_backfill = daemon
        .handle(Request::SessionUsage {
            session_id: session,
        })
        .await
        .unwrap();
    assert_eq!(after_backfill, first);
    drop(daemon);
    drop(conn);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn running_invocations_are_listed_abandoned_and_cancelled() {
    use formless_protocol::{InvocationInfo, Request};
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-inv-{short}"));
    let paths = formless_core::Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-inv-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let sid = store.create_session(None).unwrap().id;
    let daemon = std::sync::Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let out = daemon
        .call_tool_direct(&sid, "create_tool", serde_json::json!({
            "name": "slowpoke", "description": "waits", "input_schema": {"type": "object"},
            "output_schema": {}, "implementation_js": "async function run(i){ await sleep(i.ms || 0); return {}; }",
            "capabilities": []}))
        .await;
    assert!(out.contains("\"created\""), "{out}");
    let call = tokio::spawn({
        let (d, s) = (daemon.clone(), sid.clone());
        async move {
            d.call_tool_direct(&s, "slowpoke", serde_json::json!({"ms": 20000}))
                .await
        }
    });
    let list = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let v = daemon.handle(Request::ListInvocations).await.unwrap();
            let list: Vec<InvocationInfo> = serde_json::from_value(v).unwrap();
            if !list.is_empty() {
                break list;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("pending invocation never appeared within 10 seconds");
    assert_eq!(
        (list[0].tool_name.as_str(), list[0].session_id.as_str()),
        ("slowpoke", sid.as_str())
    );
    assert!(!list[0].stalled && !list[0].abandoned);
    let handle = list[0].handle.clone();
    daemon
        .handle(Request::AbandonInvocation {
            handle: handle.clone(),
        })
        .await
        .unwrap();
    let v = daemon.handle(Request::ListInvocations).await.unwrap();
    assert_eq!(v[0]["abandoned"], true);
    daemon
        .handle(Request::CancelInvocation { handle })
        .await
        .unwrap();
    let r = tokio::time::timeout(std::time::Duration::from_secs(10), call)
        .await
        .unwrap()
        .unwrap();
    assert!(
        r.contains("cancel") || r.contains("interrupt") || r.contains("abandon"),
        "{r}"
    );
    let v = daemon.handle(Request::ListInvocations).await.unwrap();
    assert_eq!(v, serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn unfinished_last_run_comes_with_the_session() {
    use formless_protocol::Request;
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-unf-{short}"));
    let paths = formless_core::Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-unf-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let s = store.create_session(None).unwrap().id;
    let daemon = std::sync::Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let get = || {
        let (d, s) = (daemon.clone(), s.clone());
        async move { d.handle(Request::GetSession { id: s }).await.unwrap() }
    };
    assert!(get().await["unfinished_run"].is_null(), "no Runs yet");
    let r = store.create_run(&s).unwrap();
    store.set_run_status(&r, "paused").unwrap();
    store.set_run_error(&r, "provider returned 503").unwrap();
    let u = get().await["unfinished_run"].clone();
    assert_eq!(
        (u["status"].as_str(), u["error"].as_str()),
        (Some("paused"), Some("provider returned 503"))
    );
    // A crash leaves the next Run "running"; recovery explains it.
    let r2 = store.create_run(&s).unwrap();
    store.mark_orphan_runs_interrupted().unwrap();
    let u = get().await["unfinished_run"].clone();
    assert_eq!(u["run_id"].as_str(), Some(r2.as_str()));
    assert!(u["error"].as_str().unwrap().contains("daemon stopped"));
    store.set_run_status(&r2, "completed").unwrap();
    assert!(get().await["unfinished_run"].is_null());
}

#[test]
fn tool_lists_omit_recent_metrics_and_details_list_recent_outcomes() {
    let store = Store::open_in_memory().unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let (t, v) = store
        .create_tool_version(
            "echo",
            "d",
            "{}",
            "{}",
            "function run(i){return i;}",
            &caps,
            64,
            "agent",
        )
        .unwrap();
    // Denied and cancelled calls say nothing about the Tool itself.
    for status in [
        "success",
        "denied",
        "failure",
        "failure",
        "cancelled",
        "success",
    ] {
        store
            .record_invocation(
                &t.id, v, None, None, None, status, "", "{}", "", "", 1, 1000,
            )
            .unwrap();
    }
    let listed = store.list_tools(false).unwrap();
    assert!(listed[0].recent.is_empty());
    // The detail lists every call, newest first.
    let d = store.tool_detail(&t.id).unwrap().unwrap();
    let statuses: Vec<&str> = d.recent_calls.iter().map(|c| c.status.as_str()).collect();
    assert_eq!(
        statuses,
        [
            "success",
            "cancelled",
            "failure",
            "failure",
            "denied",
            "success"
        ]
    );
}

#[test]
fn tool_detail_explains_what_needs_attention() {
    let store = Store::open_in_memory().unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let (t, v) = store
        .create_tool_version(
            "flaky",
            "d",
            "{}",
            "{}",
            "function run(i){return i;}",
            &caps,
            64,
            "agent",
        )
        .unwrap();
    let healthy = store.tool_detail(&t.id).unwrap().unwrap();
    assert!(healthy.attention.is_empty());
    for (status, error) in [
        ("success", ""),
        ("failure", "boom"),
        ("failure", "boom"),
        ("failure", "HTTP 503 from upstream"),
        ("failure", "HTTP 503 from upstream"),
    ] {
        store
            .record_invocation(
                &t.id, v, None, None, None, status, "", "{}", "", error, 1, 1000,
            )
            .unwrap();
    }
    store.set_consecutive_failures(&t.id, 3).unwrap();
    store.set_needs_attention(&t.id, true).unwrap();
    store.audit("user", "tool.rollback", "flaky v1").unwrap();
    let d = store.tool_detail(&t.id).unwrap().unwrap();
    let all = d.attention.join("\n");
    assert!(
        all.contains("gave up after 3 failed candidate fixes"),
        "{all}"
    );
    assert!(all.contains("only 20% of 5 calls succeed"), "{all}");
    assert!(
        all.contains("the last 4 calls failed: HTTP 503 from upstream"),
        "{all}"
    );
    assert!(all.contains("rolled back to v1"), "{all}");
}

#[test]
fn stats_can_be_limited_to_a_time_range() {
    let store = Store::open_in_memory().unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let (t, v) = store
        .create_tool_version(
            "echo",
            "d",
            "{}",
            "{}",
            "function run(i){return i;}",
            &caps,
            64,
            "agent",
        )
        .unwrap();
    for status in ["success", "failure", "success"] {
        store
            .record_invocation(
                &t.id, v, None, None, None, status, "", "{}", "", "", 1, 1000,
            )
            .unwrap();
    }
    store.record_model_outcome("m1", true, 100).unwrap();
    store.record_model_outcome("m1", false, 50).unwrap();
    let s = store.create_session(None).unwrap().id;
    store.create_run(&s).unwrap();
    let past = "2000-01-01T00:00:00+00:00";
    let future = "2999-01-01T00:00:00+00:00";

    let tools = store.tool_metrics_since(past).unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].1, 3);
    assert!((tools[0].2.unwrap() - 2.0 / 3.0).abs() < 1e-9);
    assert!(store.tool_metrics_since(future).unwrap().is_empty());

    let models = store.model_stats_since(past).unwrap();
    assert_eq!(
        (models[0].successes, models[0].failures, models[0].total_ms),
        (1, 1, 150)
    );
    assert!(store.model_stats_since(future).unwrap().is_empty());

    assert_eq!(
        store.run_metrics_for(None, 10, Some(past)).unwrap().len(),
        1
    );
    assert!(store
        .run_metrics_for(None, 10, Some(future))
        .unwrap()
        .is_empty());
    assert!(store.builtin_stats(Some(future)).unwrap().is_empty());
}

/// 👍/👎 on a Run (SPEC §8.7): a 👎 outranks inferred follow-ups, shows in
/// the summary, and can be cleared.
#[test]
fn ratings_set_the_outcome_and_summary() {
    let store = Store::open_in_memory().unwrap();
    let s = store.create_session(None).unwrap().id;
    // Nothing finished yet: nothing to rate.
    let r1 = store.create_run(&s).unwrap();
    assert_eq!(store.rate_run(&s, None, "good", None).unwrap(), None);
    store.set_run_status(&r1, "completed").unwrap();
    let r2 = store.create_run(&s).unwrap();
    store.set_run_status(&r2, "completed").unwrap();
    store.mark_last_run_followup(&s, "corrected").unwrap();
    // The latest finished Run by default.
    assert_eq!(
        store.rate_run(&s, None, "bad", Some("wrong file")).unwrap(),
        Some(r2.clone())
    );
    assert_eq!(
        store.rate_run(&s, Some(&r1), "good", None).unwrap(),
        Some(r1.clone())
    );
    let runs = store.run_metrics_for(Some(&s), 10, None).unwrap();
    let get = |id: &str| runs.iter().find(|r| r.run_id == id).unwrap().clone();
    assert_eq!(get(&r2).outcome, "rated_bad");
    assert_eq!(get(&r1).outcome, "completed");
    assert_eq!(get(&r1).rating, "good");
    let sum = summarize(&runs);
    assert_eq!((sum.rated_good, sum.rated_bad), (0.5, 0.5));
    let outcome_total =
        sum.completed + sum.interrupted + sum.paused + sum.edited + sum.corrected + sum.rated_bad;
    assert!((outcome_total - 1.0).abs() < 1e-9);
    assert!(formless_core::runs::summary_line(&sum).contains("👍 rating (non-additive)"));
    // Cleared: back to the inferred follow-up.
    store.rate_run(&s, Some(&r2), "", None).unwrap();
    let runs = store.run_metrics_for(Some(&s), 10, None).unwrap();
    assert_eq!(
        runs.iter().find(|r| r.run_id == r2).unwrap().outcome,
        "corrected"
    );
    // Another Session's Run cannot be rated from here.
    let other = store.create_session(None).unwrap().id;
    assert_eq!(
        store.rate_run(&other, Some(&r1), "bad", None).unwrap(),
        None
    );
}

#[test]
fn ratings_reject_running_paused_and_resumed_runs() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(None).unwrap().id;
    let completed = store.create_run(&session).unwrap();
    store.set_run_status(&completed, "completed").unwrap();
    let paused = store.create_run(&session).unwrap();
    store.set_run_status(&paused, "paused").unwrap();
    let running = store.create_run(&session).unwrap();
    store.set_run_status(&running, "running").unwrap();
    let resumed = store.create_run(&session).unwrap();
    store.set_run_status(&resumed, "resumed").unwrap();

    for run in [&paused, &running, &resumed] {
        for rating in ["good", "bad"] {
            assert_eq!(
                store.rate_run(&session, Some(run), rating, None).unwrap(),
                None
            );
        }
    }
    assert_eq!(
        store.rate_run(&session, None, "good", None).unwrap(),
        Some(completed.clone()),
        "default selection skips unfinished Runs"
    );
    let runs = store.run_metrics_for(Some(&session), 10, None).unwrap();
    for id in [&paused, &running, &resumed] {
        assert!(runs
            .iter()
            .find(|run| run.run_id == *id)
            .unwrap()
            .rating
            .is_empty());
    }

    let unfinished = store.create_session(None).unwrap().id;
    let paused = store.create_run(&unfinished).unwrap();
    store.set_run_status(&paused, "paused").unwrap();
    assert_eq!(
        store.rate_run(&unfinished, None, "bad", None).unwrap(),
        None
    );
}

#[test]
fn default_unrate_clears_newest_legacy_unfinished_rating() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(None).unwrap().id;
    let earlier_completed = store.create_run(&session).unwrap();
    store
        .set_run_status(&earlier_completed, "completed")
        .unwrap();
    store
        .rate_run(&session, Some(&earlier_completed), "good", None)
        .unwrap();

    let paused_legacy = store.create_run(&session).unwrap();
    store.set_run_status(&paused_legacy, "completed").unwrap();
    store
        .rate_run(&session, Some(&paused_legacy), "bad", None)
        .unwrap();
    store.set_run_status(&paused_legacy, "paused").unwrap();

    for rating in ["good", "bad"] {
        assert_eq!(store.rate_run(&session, None, rating, None).unwrap(), None);
    }
    let runs = store.run_metrics_for(Some(&session), 10, None).unwrap();
    assert_eq!(
        runs.iter()
            .find(|run| run.run_id == paused_legacy)
            .unwrap()
            .rating,
        "bad"
    );
    assert_eq!(
        runs.iter()
            .find(|run| run.run_id == earlier_completed)
            .unwrap()
            .rating,
        "good"
    );

    assert_eq!(
        store.rate_run(&session, None, "", None).unwrap(),
        Some(paused_legacy.clone())
    );
    let runs = store.run_metrics_for(Some(&session), 10, None).unwrap();
    let rating = |run_id: &str| {
        runs.iter()
            .find(|run| run.run_id == run_id)
            .unwrap()
            .rating
            .as_str()
    };
    assert_eq!(rating(&paused_legacy), "");
    assert_eq!(rating(&earlier_completed), "good");

    let second_session = store.create_session(None).unwrap().id;
    let older_rated = store.create_run(&second_session).unwrap();
    store.set_run_status(&older_rated, "completed").unwrap();
    store
        .rate_run(&second_session, Some(&older_rated), "good", None)
        .unwrap();
    let newer_unrated = store.create_run(&second_session).unwrap();
    store.set_run_status(&newer_unrated, "completed").unwrap();

    assert_eq!(
        store.rate_run(&second_session, None, "", None).unwrap(),
        Some(newer_unrated.clone())
    );
    let runs = store
        .run_metrics_for(Some(&second_session), 10, None)
        .unwrap();
    assert_eq!(
        runs.iter()
            .find(|run| run.run_id == older_rated)
            .unwrap()
            .rating,
        "good"
    );
}

#[test]
fn explicit_unrate_clears_only_existing_legacy_unfinished_ratings() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(None).unwrap().id;
    let paused_legacy = store.create_run(&session).unwrap();
    store.set_run_status(&paused_legacy, "completed").unwrap();
    store
        .rate_run(&session, Some(&paused_legacy), "bad", None)
        .unwrap();
    store.set_run_status(&paused_legacy, "paused").unwrap();

    assert_eq!(
        store
            .rate_run(&session, Some(&paused_legacy), "", None)
            .unwrap(),
        Some(paused_legacy.clone())
    );
    for rating in ["good", "bad"] {
        assert_eq!(
            store
                .rate_run(&session, Some(&paused_legacy), rating, None)
                .unwrap(),
            None
        );
    }
    assert_eq!(
        store
            .rate_run(&session, Some(&paused_legacy), "", None)
            .unwrap(),
        None
    );
    let run = store
        .run_metrics_for(Some(&session), 10, None)
        .unwrap()
        .into_iter()
        .find(|run| run.run_id == paused_legacy)
        .unwrap();
    assert!(run.rating.is_empty());
}

#[test]
fn clearing_bad_rating_restores_corrections_in_either_order() {
    for correction_first in [true, false] {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(None).unwrap().id;
        let run = store.create_run(&session).unwrap();
        store.set_run_status(&run, "completed").unwrap();
        if correction_first {
            store.mark_last_run_followup(&session, "corrected").unwrap();
        }
        store.rate_run(&session, Some(&run), "bad", None).unwrap();
        if !correction_first {
            store.mark_last_run_followup(&session, "edited").unwrap();
        }
        let outcome = || {
            store
                .run_metrics_for(Some(&session), 10, None)
                .unwrap()
                .into_iter()
                .find(|metric| metric.run_id == run)
                .unwrap()
                .outcome
        };

        assert_eq!(
            outcome(),
            "rated_bad",
            "the explicit rating remains authoritative until cleared"
        );
        store.rate_run(&session, Some(&run), "", None).unwrap();
        assert_eq!(
            outcome(),
            if correction_first {
                "corrected"
            } else {
                "edited"
            }
        );
    }
}

/// The queue can be edited, reordered and pruned before it is sent
/// (SPEC §5.3).
#[test]
fn queued_messages_can_be_edited_moved_and_removed() {
    let store = Store::open_in_memory().unwrap();
    let s = store.create_session(None).unwrap().id;
    for t in ["a", "b", "c"] {
        store.enqueue_message(&s, t).unwrap();
    }
    let texts = |st: &Store| st.list_queued_messages(&s).unwrap();
    let items = store.queued_items(&s).unwrap();
    assert_eq!(items.len(), 3);
    assert!(store.edit_queued(&s, items[1].id, Some("B")).unwrap());
    assert_eq!(texts(&store), ["a", "B", "c"]);
    // Positions swap while IDs and their text stay together.
    assert_eq!(
        store.move_queued(&s, items[2].id, true).unwrap(),
        Some(items[2].id)
    );
    assert_eq!(texts(&store), ["a", "c", "B"]);
    assert_eq!(store.move_queued(&s, items[0].id, true).unwrap(), None);
    assert_eq!(store.move_queued(&s, items[1].id, false).unwrap(), None);
    assert!(store.edit_queued(&s, items[0].id, None).unwrap());
    assert_eq!(texts(&store), ["c", "B"]);
    // Sent (popped) messages are no longer editable; other Sessions' ids
    // do not match.
    store.pop_queued_message(&s).unwrap();
    assert!(!store.edit_queued(&s, items[2].id, Some("x")).unwrap());
    let other = store.create_session(None).unwrap().id;
    assert!(!store.edit_queued(&other, items[2].id, None).unwrap());
    assert_eq!(texts(&store), ["B"]);
}
