//! Orchestration scripts (SPEC §7.12): `run_script` fans out over registry
//! Tools in parallel with no Capabilities of its own, asks approval for its
//! `uses` list up front, records its nested Invocations under it, and can
//! be saved as a Tool.

#[path = "support/env.rs"]
mod credential_env;

use formless_core::daemon::Daemon;
use formless_core::storage::Store;
use formless_core::{Config, Paths};
use formless_runtime::Capabilities;
use serde_json::{json, Value};
use std::sync::Arc;

fn temp_paths(tag: &str) -> Paths {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-{tag}-{short}"));
    Paths::from_dirs(base.join("d"), base.join("c")).unwrap()
}

fn seed(store: &Store, name: &str, code: &str, caps: &[&str]) -> String {
    store
        .create_tool_version(
            name,
            "test tool",
            r#"{"type":"object","properties":{"n":{"type":"integer"}}}"#,
            "{}",
            code,
            &Capabilities::parse(&caps.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap(),
            256,
            "agent",
        )
        .unwrap()
        .0
        .id
}

/// A daemon with `slow_double` (300 ms, returns n*2) in the registry.
fn setup(
    _env: &credential_env::EnvGuard,
    tag: &str,
    cfg: Config,
) -> (Paths, Store, String, Arc<Daemon>) {
    let paths = temp_paths(tag);
    cfg.save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    seed(
        &store,
        "slow_double",
        "function run(i){ sleep(300); return i.n * 2; }",
        &[],
    );
    let session = store.create_session(None).unwrap().id;
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    (paths, store, session, daemon)
}

async fn script(daemon: &Arc<Daemon>, session: &str, args: Value) -> String {
    daemon.call_tool_direct(session, "run_script", args).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_named_call_cannot_replace_the_dispatcher() {
    let env = credential_env::EnvGuard::isolated();
    let (_paths, store, session, daemon) = setup(&env, "call-name", Config::default());
    // These are legal registry names, including the special JS object key.
    for name in ["call", "other", "__proto__"] {
        formless_core::tools::validate_name(name).unwrap();
        seed(
            &store,
            name,
            &format!("function run(i) {{ return {{tool: '{name}', input: i}}; }}"),
            &[],
        );
    }
    let out = script(&daemon, &session, json!({
        "code": "return await Promise.all([tools.call('call', {n: 1}), tools.call('other', {n: 2}), tools.other({n: 3}), tools.__proto__({n: 4})]);",
        "uses": ["call", "other", "__proto__"],
        "save_as": {"name":"call_both", "description":"Call both tools", "input_schema":{"type":"object"}, "output_schema":{"type":"array"}}
    })).await;
    let out: Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("script returned invalid JSON: {e}: {out}"));
    let expected = json!([
        {"tool":"call", "input":{"n":1}}, {"tool":"other", "input":{"n":2}},
        {"tool":"other", "input":{"n":3}}, {"tool":"__proto__", "input":{"n":4}}
    ]);
    assert_eq!(out["result"], expected);
    assert_eq!(out["saved"]["created"], json!("call_both"));
    let (saved, ok) = daemon
        .call_tool_direct_outcome(&session, "call_both", json!({}))
        .await;
    assert!(ok, "{saved}");
    assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_fan_out_in_parallel_and_return_only_the_result() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, _store, session, daemon) = setup(&env, "fan", Config::default());
    let started = std::time::Instant::now();
    let out = script(
        &daemon,
        &session,
        json!({
            "code": "const xs = await Promise.all([1, 2, 3, 4].map(n => tools.slow_double({n})));\nreturn xs.reduce((a, b) => a + b, 0);",
            "uses": ["slow_double"]
        }),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({"result": 20}),
        "{out}"
    );
    // Four 300 ms calls one after another would take 1.2 s.
    assert!(started.elapsed() < std::time::Duration::from_millis(1100));

    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let (children, parents): (i64, i64) = db
        .query_row(
            "SELECT count(*), count(DISTINCT parent_id) FROM invocations \
             WHERE parent_id LIKE 'script:%' AND status='success'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((children, parents), (4, 1));
    let status: String = db
        .query_row("SELECT status FROM scripts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "success");
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_have_no_ambient_authority_and_only_reach_their_uses() {
    let env = credential_env::EnvGuard::isolated();
    let (_paths, store, session, daemon) = setup(&env, "authority", Config::default());
    seed(&store, "other", "function run(){ return 'reached'; }", &[]);
    let out = script(
        &daemon,
        &session,
        json!({
            "code": "return [typeof fetch, typeof fs, typeof process, typeof store, typeof llm, typeof agents].join(',');",
            "uses": []
        }),
    )
    .await;
    assert!(
        out.contains("undefined,undefined,undefined,undefined,undefined,undefined"),
        "{out}"
    );

    // Neither the script's `tools` nor the global bridge reaches a Tool
    // outside the uses list.
    let out = script(
        &daemon,
        &session,
        json!({
            "code": "const r = [];\n\
                     try { await tools.call('other', {}); r.push('local'); } catch (e) { r.push(e.message); }\n\
                     try { await globalThis.tools.call('other', {}); r.push('global'); } catch (e) { r.push(e.message); }\n\
                     return r;",
            "uses": ["slow_double"]
        }),
    )
    .await;
    let r: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(r["result"].as_array().map(Vec::len), Some(2), "{out}");
    for msg in r["result"].as_array().unwrap() {
        assert!(
            msg.as_str()
                .unwrap()
                .contains("not in this script's uses list"),
            "{out}"
        );
    }

    let out = script(
        &daemon,
        &session,
        json!({"code": "return 1;", "uses": ["create_tool"]}),
    )
    .await;
    assert!(out.contains("is a built-in"), "{out}");
    let out = script(
        &daemon,
        &session,
        json!({"code": "return 1;", "uses": ["missing"]}),
    )
    .await;
    assert!(out.contains("no tool named 'missing'"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_forgets_await_fails() {
    let env = credential_env::EnvGuard::isolated();
    let (_paths, _store, session, daemon) = setup(&env, "noawait", Config::default());
    let out = script(
        &daemon,
        &session,
        json!({"code": "const x = tools.slow_double({n: 2});\nreturn x * 2;", "uses": ["slow_double"]}),
    )
    .await;
    assert!(out.contains("await every call"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_ask_approval_for_their_uses_before_running() {
    let env = credential_env::EnvGuard::isolated();
    let mut cfg = Config::default();
    cfg.security.secure = true;
    let (paths, store, session, daemon) = setup(&env, "approve", cfg);
    seed(&store, "pinger", "function run(){ return 1; }", &["net"]);
    // No client is attached to answer, so the approval fails closed and no
    // nested Tool runs, including the one that needs no approval.
    let out = script(
        &daemon,
        &session,
        json!({"code": "await tools.slow_double({n: 1});\nreturn await tools.pinger({});", "uses": ["slow_double", "pinger"], "input": {"api_token": "approval-secret-probe"}}),
    )
    .await;
    assert!(
        out.contains("user denied approval for tool 'pinger'"),
        "{out}"
    );
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let wrappers: i64 = db
        .query_row(
            "SELECT count(*) FROM invocations WHERE tool_id='builtin:run_script' AND status='failure'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let children: i64 = db
        .query_row(
            "SELECT count(*) FROM invocations WHERE tool_id<>'builtin:run_script'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let scripts: i64 = db
        .query_row("SELECT count(*) FROM scripts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(wrappers, 1);
    let wrapper_input: String = db
        .query_row(
            "SELECT input FROM invocations WHERE tool_id='builtin:run_script' AND status='failure'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&wrapper_input).unwrap()["input"]["api_token"],
        "[redacted]"
    );
    // The internal wrapper has no registry code, so it cannot depend on a module.
    assert!(store.module_dependents("unused_module").unwrap().is_empty());
    assert_eq!(children, 0);
    assert_eq!(scripts, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_script_becomes_a_composing_tool() {
    let env = credential_env::EnvGuard::isolated();
    let (_paths, store, session, daemon) = setup(&env, "save", Config::default());
    let out = script(
        &daemon,
        &session,
        json!({
            "code": "const xs = await Promise.all(input.ns.map(n => tools.slow_double({n})));\nreturn xs;",
            "uses": ["slow_double"],
            "input": {"ns": [1, 2]},
            "save_as": {
                "name": "double_all",
                "description": "Double every number",
                "input_schema": {"type": "object", "properties": {"ns": {"type": "array", "items": {"type": "integer"}}}, "required": ["ns"]},
                "output_schema": {"type": "array"}
            }
        }),
    )
    .await;
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["result"], json!([2, 4]), "{out}");
    assert_eq!(v["saved"]["created"], "double_all", "{out}");
    let (_, ver) = store.get_tool_by_name("double_all").unwrap().unwrap();
    assert!(ver.capabilities.is_empty());

    let out = daemon
        .call_tool_direct(&session, "double_all", json!({"ns": [5]}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!([10]),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_script_across_sessions_is_flagged_for_saving() {
    let env = credential_env::EnvGuard::isolated();
    let mut cfg = Config::default();
    cfg.scripts.recurrence_threshold = 2;
    let (_paths, store, first, daemon) = setup(&env, "recur", cfg);
    let run = |session: String, n: i64| {
        let daemon = daemon.clone();
        async move {
            let out = script(
                &daemon,
                &session,
                json!({"code": format!("return await tools.slow_double({{n: {n}}});"), "uses": ["slow_double"]}),
            )
            .await;
            serde_json::from_str::<Value>(&out).unwrap()
        }
    };
    assert!(run(first.clone(), 1).await.get("hint").is_none());
    // Same session again: still one session.
    assert!(run(first, 2).await.get("hint").is_none());
    let second = store.create_session(None).unwrap().id;
    let v = run(second, 3).await;
    assert!(v["hint"].as_str().unwrap().contains("2 sessions"), "{v}");
    let recurring = store.recurring_scripts(2, 5).unwrap();
    assert_eq!(recurring.len(), 1);
    assert_eq!(recurring[0].0, 2);
    assert_eq!(recurring[0].1, vec!["slow_double".to_string()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_past_its_timeout_is_stopped() {
    let env = credential_env::EnvGuard::isolated();
    let mut cfg = Config::default();
    cfg.scripts.timeout_secs = 1;
    let (_paths, _store, session, daemon) = setup(&env, "timeout", cfg);
    let started = std::time::Instant::now();
    let out = script(
        &daemon,
        &session,
        json!({"code": "await new Promise(r => setTimeout(r, 10000));\nreturn 1;", "uses": []}),
    )
    .await;
    assert!(out.contains("scripts.timeout_secs"), "{out}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mixed_step_attributes_a_script_share_to_its_real_children() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, store, session, daemon) = setup(&env, "tokens-mixed", Config::default());
    let tool_id = store.get_tool_by_name("slow_double").unwrap().unwrap().0.id;
    let since = chrono::Utc::now().to_rfc3339();
    let direct = daemon
        .call_tool_direct(&session, "slow_double", json!({"n": 2}))
        .await;
    assert_eq!(serde_json::from_str::<Value>(&direct).unwrap(), json!(4));
    let output = script(
        &daemon,
        &session,
        json!({
            "code": "return await Promise.all([tools.slow_double({n: 3}), tools.slow_double({n: 4})]);",
            "uses": ["slow_double"]
        }),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&output).unwrap()["result"],
        json!([6, 8])
    );

    store
        .record_usage(
            &session,
            "direct",
            "m",
            &formless_core::provider::Usage {
                prompt_tokens: 101,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .attribute_step_tokens("direct", &since, 101, 2, 100)
        .unwrap();

    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let script_id: String = db
        .query_row("SELECT id FROM scripts WHERE run_id='direct'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let (wrapper_id, wrapper_tokens, wrapper_input): (String, i64, String) = db
        .query_row(
            "SELECT id,tokens,input FROM invocations WHERE id=?1 AND run_id='direct'",
            [&script_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(wrapper_id, script_id);
    assert_eq!(wrapper_tokens, 0);
    let wrapper_input: Value = serde_json::from_str(&wrapper_input).unwrap();
    assert_eq!(wrapper_input["uses"], json!(["slow_double"]));
    assert!(wrapper_input["code"].as_str().is_some());
    let direct_tokens: i64 = db
        .query_row(
            "SELECT tokens FROM invocations WHERE tool_id=?1 AND run_id='direct' AND parent_id IS NULL",
            [&tool_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(direct_tokens, 50);
    let mut statement = db
        .prepare("SELECT tokens FROM invocations WHERE run_id='direct' AND parent_id=?1 ORDER BY created_at,id")
        .unwrap();
    let children = statement
        .query_map([format!("script:{wrapper_id}")], |r| r.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(children, vec![25, 25]);
    let attributed: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(tokens),0) FROM invocations WHERE run_id='direct'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let usage = store.run_usage("direct").unwrap();
    assert_eq!(attributed, 100);
    assert_eq!(
        usage.prompt_tokens + usage.completion_tokens - attributed as u64,
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn script_only_step_splits_remainder_and_preserves_owned_tokens() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, store, session, daemon) = setup(&env, "tokens-script-only", Config::default());
    let tool_id = store.get_tool_by_name("slow_double").unwrap().unwrap().0.id;
    let since = chrono::Utc::now().to_rfc3339();
    let output = script(
        &daemon,
        &session,
        json!({
            "code": "return await Promise.all([tools.slow_double({n: 3}), tools.slow_double({n: 4})]);",
            "uses": ["slow_double"]
        }),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&output).unwrap()["result"],
        json!([6, 8])
    );

    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let script_id: String = db
        .query_row("SELECT id FROM scripts WHERE run_id='direct'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let parent_id = format!("script:{script_id}");
    let mut statement = db
        .prepare("SELECT id FROM invocations WHERE run_id='direct' AND parent_id=?1 ORDER BY created_at,id")
        .unwrap();
    let children = statement
        .query_map([&parent_id], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(children.len(), 2);
    let cross_run = store
        .start_invocation(
            &tool_id,
            1,
            Some(&session),
            Some("other"),
            Some(&parent_id),
            "{}",
        )
        .unwrap();
    store.add_invocation_tokens(&parent_id, 3).unwrap();
    store
        .add_invocation_model_use(&parent_id, 3, Some(0.01))
        .unwrap();
    store.add_invocation_tokens(&children[0], 5).unwrap();
    store
        .add_invocation_model_use(&children[0], 5, Some(0.02))
        .unwrap();
    store
        .record_usage_from(
            &session,
            "direct",
            "m",
            &formless_core::provider::Usage {
                prompt_tokens: 8,
                ..Default::default()
            },
            "llm",
        )
        .unwrap();
    store
        .record_usage(
            &session,
            "direct",
            "m",
            &formless_core::provider::Usage {
                prompt_tokens: 101,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .attribute_step_tokens("direct", &since, 101, 1, 100)
        .unwrap();

    let wrapper: (i64, i64) = db
        .query_row(
            "SELECT tokens,model_tokens FROM invocations WHERE id=?1",
            [&script_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(wrapper, (3, 3));
    let child_tokens = children
        .iter()
        .map(|id| {
            db.query_row("SELECT tokens FROM invocations WHERE id=?1", [id], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(child_tokens, vec![56, 50]);
    assert_eq!(
        db.query_row(
            "SELECT tokens FROM invocations WHERE id=?1",
            [&cross_run],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    let attributed: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(tokens),0) FROM invocations WHERE run_id='direct'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let usage = store.run_usage("direct").unwrap();
    assert_eq!(
        attributed as u64,
        usage.prompt_tokens + usage.completion_tokens
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_script_wrapper_keeps_its_share_without_becoming_replayable() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, store, session, daemon) = setup(&env, "tokens-empty", Config::default());
    let since = chrono::Utc::now().to_rfc3339();
    let output = script(&daemon, &session, json!({"code": "return 1;", "uses": []})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&output).unwrap()["result"],
        json!(1)
    );
    let second_output = script(&daemon, &session, json!({"code": "return 2;", "uses": []})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&second_output).unwrap()["result"],
        json!(2)
    );
    store
        .record_usage(
            &session,
            "direct",
            "m",
            &formless_core::provider::Usage {
                prompt_tokens: 17,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .attribute_step_tokens("direct", &since, 17, 2, 100)
        .unwrap();

    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let wrappers: Vec<(String, String, i64, i64)> = {
        let mut statement = db
            .prepare(
                "SELECT i.id,i.tool_id,i.tokens,i.retried FROM invocations i \
                 JOIN scripts s ON s.id=i.id WHERE i.run_id='direct' ORDER BY i.created_at,i.id",
            )
            .unwrap();
        statement
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(wrappers.len(), 2);
    assert!(wrappers.iter().all(|(_, tool_id, tokens, retried)| {
        tool_id == "builtin:run_script" && *tokens == 8 && *retried == 0
    }));
    let tool_id = wrappers[0].1.clone();
    let attributed: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(tokens),0) FROM invocations WHERE run_id='direct'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(attributed, 16);
    assert_eq!(
        store.run_usage("direct").unwrap().prompt_tokens - attributed as u64,
        1
    );
    let recorded_calls = store.run_invocations("direct").unwrap();
    assert!(recorded_calls.is_empty());
    let recap_calls = store.run_calls("direct").unwrap();
    assert_eq!(
        recap_calls.iter().find(|(name, _, _)| name == "run_script"),
        Some(&("run_script".to_string(), 2, 0))
    );
    assert!(store
        .list_tool_summaries(true)
        .unwrap()
        .iter()
        .all(|tool| tool.id != tool_id));
    assert!(store.get_tool_current(&tool_id).unwrap().is_none());
    assert!(store.get_tool_by_name("run_script").unwrap().is_none());
    let definitions = formless_core::tools::tool_definitions(&store, Some(&session), 20).unwrap();
    assert_eq!(
        definitions
            .iter()
            .filter(|definition| definition["function"]["name"] == "run_script")
            .count(),
        1
    );
    assert!(store.replay_set(&tool_id).unwrap().is_empty());
    store.enqueue_optimise(&tool_id).unwrap();
    assert!(!store.optimise_queue().unwrap().contains(&tool_id));
}

/// Division must not erase which local Tool a script calls from recurrence.
#[tokio::test(flavor = "multi_thread")]
async fn division_scripts_count_distinct_tool_calls_and_exact_repeats() {
    let env = credential_env::EnvGuard::isolated();
    for prefix in ["let count=4; count++", "const ratio={n:1}"] {
        let mut cfg = Config::default();
        cfg.naming.enabled = false;
        cfg.scripts.recurrence_threshold = 2;
        let (_paths, store, first, daemon) = setup(&env, "division-recur", cfg);
        seed(&store, "first_tool", "function run(){ return 1; }", &[]);
        seed(&store, "second_tool", "function run(){ return 2; }", &[]);
        let run = |session: String, tool: &'static str| {
            let daemon = daemon.clone();
            let code = format!("{prefix} / 2; return await tools.{tool}({{n:1}});");
            async move {
                let out = script(
                    &daemon,
                    &session,
                    json!({"code":code,"uses":["first_tool","second_tool"]}),
                )
                .await;
                serde_json::from_str::<Value>(&out).unwrap()
            }
        };
        let a = run(first, "first_tool").await;
        assert_eq!(a["result"], 1, "{prefix}: {a}");
        assert!(a.get("hint").is_none());
        let second = store.create_session(None).unwrap().id;
        let b = run(second, "second_tool").await;
        assert_eq!(b["result"], 2, "{prefix}: {b}");
        assert!(
            b.get("hint").is_none(),
            "different Tool was falsely counted as recurrence: {prefix}: {b}"
        );
        let third = store.create_session(None).unwrap().id;
        let c = run(third, "second_tool").await;
        assert_eq!(c["result"], 2, "{prefix}: {c}");
        assert!(
            c["hint"].as_str().unwrap().contains("2 sessions"),
            "{prefix}: {c}"
        );
        let recurring = store.recurring_scripts(2, 5).unwrap();
        assert_eq!(recurring.len(), 1, "{prefix}: {recurring:?}");
        assert_eq!(recurring[0].0, 2);
    }
}
