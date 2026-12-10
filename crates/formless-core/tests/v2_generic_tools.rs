//! v2.1 generic Tools (SPEC §7.4/§7.7/§8.1): input-bound Capability
//! scopes give one generic Tool exactly the paths it is called with, and
//! session spread flags Tools that look project-specific.

use formless_core::daemon::Daemon;
use formless_core::optimiser::{is_narrow, scenario_cases};
use formless_core::provider::SYSTEM_PROMPT;
use formless_core::storage::Store;
use formless_core::{Config, Paths};
use formless_runtime::Capabilities;
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

fn temp_paths(tag: &str) -> Paths {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    // Use the identity the runtime records for successful filesystem operations.
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("fl-{tag}-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-{tag}-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    paths
}

fn seed_reader(paths: &Paths) {
    let store = Store::open(&paths.db_file()).unwrap();
    let schema = r#"{"type":"object","properties":{"path":{"type":"string"},"also":{"type":"string"}},"required":["path"]}"#;
    store
        .create_tool_version(
            "read_text_file",
            "Read a UTF-8 text file",
            schema,
            r#"{"type":"string"}"#,
            "function run(i){ return fs.read(i.also || i.path); }",
            &Capabilities::parse(&["fs:read:$input.path".into()]).unwrap(),
            256,
            "agent",
        )
        .unwrap();
}

fn seed_signature_reader(paths: &Paths, directory: &std::path::Path) {
    let store = Store::open(&paths.db_file()).unwrap();
    let schema = r#"{"type":"object","properties":{"path":{"type":"string"},"noop":{"type":"boolean"},"failAfterRead":{"type":"string","enum":["unrelated","same-target"]}},"required":["path"]}"#;
    let caps = Capabilities::parse(&[format!("fs:read:{}", directory.to_string_lossy())]).unwrap();
    store
        .create_tool_version(
            "signature_reader",
            "Read a file or return without reading",
            schema,
            r#"{"type":"string"}"#,
            "function run(i){ if (i.noop) return 'no-op'; const value = fs.read(i.path); if (i.failAfterRead === 'unrelated') throw new TypeError('later unrelated failure'); if (i.failAfterRead === 'same-target') throw new Error('ENOENT: open ' + i.path); return value; }",
            &caps,
            256,
            "test",
        )
        .unwrap();
}

fn seed_signature_fetchers(paths: &Paths) {
    let store = Store::open(&paths.db_file()).unwrap();
    let schema = r#"{"type":"object","properties":{"request":{"type":"string"},"url":{"type":"string"}},"required":["request","url"]}"#;
    let caps = Capabilities::parse(&["net:127.0.0.1".into()]).unwrap();
    let code = "function run(i) { const r = fetch(i.url); if (r.status === 403) throw new Error('HTTP 403 from ' + r.url); return r.status; }";
    for name in ["failure_fetch_a", "failure_fetch_b"] {
        store
            .create_tool_version(
                name,
                "Fetch a fixture response",
                schema,
                r#"{"type":"number"}"#,
                code,
                &caps,
                256,
                "test",
            )
            .unwrap();
    }
}

fn seed_signature_type_error(paths: &Paths) {
    Store::open(&paths.db_file())
        .unwrap()
        .create_tool_version(
            "fixture_type_error",
            "Raise a synthetic JavaScript TypeError",
            r#"{"type":"object","properties":{"fail":{"type":"boolean"}},"required":["fail"]}"#,
            r#"{"type":"string"}"#,
            "function run(i) { if (!i.fail) return 'ok'; throw new TypeError('synthetic <x-probe>escaped marker</x-probe>'); }",
            &Capabilities::parse(&Vec::<String>::new()).unwrap(),
            256,
            "test",
        )
        .unwrap();
}

fn seed_signature_primitive_throw(paths: &Paths) {
    Store::open(&paths.db_file())
        .unwrap()
        .create_tool_version(
            "fixture_primitive_throw",
            "Throw a synthetic primitive value",
            r#"{"type":"object"}"#,
            r#"{"type":"string"}"#,
            "function run() { throw Symbol('synthetic primitive throw'); }",
            &Capabilities::parse(&Vec::<String>::new()).unwrap(),
            256,
            "test",
        )
        .unwrap();
}

fn seed_signature_renamer(paths: &Paths, directory: &std::path::Path) {
    let caps = Capabilities::parse(&[
        format!("fs:read:{}", directory.display()),
        format!("fs:write:{}", directory.display()),
    ])
    .unwrap();
    Store::open(&paths.db_file())
        .unwrap()
        .create_tool_version(
            "signature_renamer",
            "Rename a file or read its source",
            r#"{"type":"object","properties":{"from":{"type":"string"},"to":{"type":"string"},"read":{"type":"boolean"}},"required":["from","to"]}"#,
            r#"{"type":"string"}"#,
            "function run(i) { if (i.read) return fs.read(i.from); fs.rename(i.from, i.to); return 'renamed'; }",
            &caps,
            256,
            "test",
        )
        .unwrap();
}

async fn forbidden_fixture() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let request_len = stream.read(&mut request).await.unwrap();
            assert!(request_len > 0, "HTTP fixture should receive a request");
            stream
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        }
    });
    (base, server)
}

#[tokio::test]
async fn genuine_runtime_type_errors_keep_type_without_tool_context_in_signature() {
    let paths = temp_paths("signature-type-error");
    seed_signature_type_error(&paths);
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let store = Store::open(&paths.db_file()).unwrap();
    let session = store.create_session(None).unwrap().id;
    let error = call_named(
        &daemon,
        &session,
        "fixture_type_error",
        json!({"fail": true, "marker": "synthetic-input-canary"}),
    )
    .await
    .unwrap_err();
    assert!(
        error.contains("TypeError: synthetic <x-probe>escaped marker</x-probe>"),
        "{error}"
    );
    let signatures = store.list_failure_signatures().unwrap();
    assert_eq!(signatures.len(), 1, "{signatures:#?}");
    let signature = &signatures[0];
    assert_eq!(signature.error_class, "type_error");
    assert!(!signature.environmental);
    for secret in [
        "function run",
        "synthetic-input-canary",
        "input:",
        "Tool call chain:",
    ] {
        assert!(!signature.message_template.contains(secret));
        assert!(!signature.example.contains(secret));
    }
}

#[tokio::test]
async fn genuine_primitive_throws_are_serialized_and_do_not_hang() {
    let paths = temp_paths("signature-primitive-throw");
    seed_signature_primitive_throw(&paths);
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let store = Store::open(&paths.db_file()).unwrap();
    let session = store.create_session(None).unwrap().id;
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call_named(&daemon, &session, "fixture_primitive_throw", json!({})),
    )
    .await
    .expect("a primitive throw must settle the Tool Invocation")
    .unwrap_err();
    assert!(
        error.contains("Symbol(synthetic primitive throw)"),
        "{error}"
    );
    let signatures = store.list_failure_signatures().unwrap();
    assert_eq!(signatures.len(), 1, "{signatures:#?}");
    assert_eq!(signatures[0].error_class, "other");
}

#[tokio::test]
async fn actual_missing_source_rename_recovers_after_reading_that_source() {
    let paths = temp_paths("signature-rename-recovery");
    let directory = paths.data_dir.parent().unwrap().join("rename-root");
    std::fs::create_dir_all(&directory).unwrap();
    seed_signature_renamer(&paths, &directory);
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let store = Store::open(&paths.db_file()).unwrap();
    let session = store.create_session(None).unwrap().id;
    let source = directory.join("missing source.txt");
    let destination = directory.join("destination folder with spaces.txt");
    let input = json!({
        "from": source.to_string_lossy().to_string(),
        "to": destination.to_string_lossy().to_string(),
        "read": false
    });
    let error = call_named(&daemon, &session, "signature_renamer", input)
        .await
        .unwrap_err();
    assert!(
        error.contains(&format!(
            "rename {} -> {}",
            source.display(),
            destination.display()
        )),
        "{error}"
    );
    let active = store.list_failure_signatures().unwrap().pop().unwrap();
    assert_eq!(active.error_class, "path_missing");
    assert_eq!(active.status, "active");
    assert!(!active.message_template.contains("destination folder"));

    let next_destination = directory.join("another destination with extra words.txt");
    let repeated_error = call_named(
        &daemon,
        &session,
        "signature_renamer",
        json!({
            "from": source.to_string_lossy().to_string(),
            "to": next_destination.to_string_lossy().to_string(),
            "read": false
        }),
    )
    .await
    .unwrap_err();
    assert!(
        repeated_error.contains(&format!(
            "rename {} -> {}",
            source.display(),
            next_destination.display()
        )),
        "{repeated_error}"
    );
    let signatures = store.list_failure_signatures().unwrap();
    assert_eq!(signatures.len(), 1, "{signatures:#?}");
    assert_eq!(signatures[0].failures, 2);
    assert!(!signatures[0].message_template.contains("destination"));
    assert!(!signatures[0].example.contains("destination"));

    std::fs::write(&source, "restored").unwrap();
    let output = call_named(
        &daemon,
        &session,
        "signature_renamer",
        json!({
            "from": source.to_string_lossy().to_string(),
            "to": destination.to_string_lossy().to_string(),
            "read": true
        }),
    )
    .await
    .unwrap();
    assert_eq!(output, "restored");
    let recovered = store.list_failure_signatures().unwrap().pop().unwrap();
    assert_eq!(recovered.status, "cleared");
}

async fn call(daemon: &Arc<Daemon>, session: &str, input: Value) -> Result<Value, String> {
    call_named(daemon, session, "read_text_file", input).await
}

async fn call_named(
    daemon: &Arc<Daemon>,
    session: &str,
    tool_name: &str,
    input: Value,
) -> Result<Value, String> {
    daemon
        .clone()
        .execute_tool_value(
            session.into(),
            "run".into(),
            tool_name.into(),
            input,
            0,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            CancellationToken::new(),
            Config::default(),
            true,
        )
        .await
        .map(|(v, _)| v)
}

#[tokio::test]
async fn input_bound_scope_grants_exactly_the_called_path() {
    let paths = temp_paths("gen");
    seed_reader(&paths);
    // Project input is outside the daemon's protected data/config roots.
    // Keep both sibling files together so the exact-boundary oracle remains.
    let dir = paths.data_dir.parent().unwrap().join("project");
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
    std::fs::write(&a, "alpha").unwrap();
    std::fs::write(&b, "beta").unwrap();
    let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());

    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let s1 = Store::open(&paths.db_file())
        .unwrap()
        .create_session(None)
        .unwrap()
        .id;

    // The same generic Tool reads whichever file it is called with.
    assert_eq!(
        call(&daemon, &s1, json!({"path": a})).await.unwrap(),
        "alpha"
    );
    assert_eq!(
        call(&daemon, &s1, json!({"path": b})).await.unwrap(),
        "beta"
    );

    // ...but nothing outside what the bound field names.
    let err = call(&daemon, &s1, json!({"path": a, "also": b}))
        .await
        .unwrap_err();
    assert!(err.contains("outside granted roots"), "{err}");

    // Spread: three calls, one Session -> flagged as possibly over-specific.
    let store = Store::open(&paths.db_file()).unwrap();
    let (info, _) = store.get_tool_by_name("read_text_file").unwrap().unwrap();
    let m = store.tool_metrics(&info.id, None).unwrap();
    assert_eq!((m.total, m.sessions), (3, 1));
    assert!(is_narrow(&m));

    // Used from a second Session: no longer flagged.
    let s2 = store.create_session(None).unwrap().id;
    call(&daemon, &s2, json!({"path": a})).await.unwrap();
    let m = store.tool_metrics(&info.id, None).unwrap();
    assert_eq!(m.sessions, 2);
    assert!(!is_narrow(&m));
}

#[tokio::test]
async fn unbindable_input_is_a_validation_failure() {
    let paths = temp_paths("genv");
    seed_reader(&paths);
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let s = Store::open(&paths.db_file())
        .unwrap()
        .create_session(None)
        .unwrap()
        .id;
    // Schema-valid (path is a string) but empty, so it cannot bind.
    let err = call(&daemon, &s, json!({"path": ""})).await.unwrap_err();
    assert!(err.contains("input.path"), "{err}");
    let store = Store::open(&paths.db_file()).unwrap();
    let (info, _) = store.get_tool_by_name("read_text_file").unwrap().unwrap();
    assert_eq!(
        store
            .tool_metrics(&info.id, None)
            .unwrap()
            .validation_failures,
        1
    );
}

#[tokio::test]
async fn environmental_signature_recovers_only_after_matching_live_filesystem_success() {
    let paths = temp_paths("signature-recovery");
    let directory = paths.data_dir.parent().unwrap().join("project");
    std::fs::create_dir_all(&directory).unwrap();
    let target = directory.join("target.txt");
    let unrelated = directory.join("unrelated.txt");
    std::fs::write(&unrelated, "unrelated").unwrap();
    seed_signature_reader(&paths, &directory);

    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let store = Store::open(&paths.db_file()).unwrap();
    let session = store.create_session(None).unwrap().id;
    let (tool, _) = store.get_tool_by_name("signature_reader").unwrap().unwrap();
    store
        .record_invocation(
            &tool.id,
            1,
            Some(&session),
            None,
            None,
            "failure",
            "",
            "{}",
            "",
            &format!("ENOENT: open {}", target.display()),
            1,
            100,
        )
        .unwrap();
    let signature = store
        .list_failure_signatures()
        .unwrap()
        .into_iter()
        .find(|signature| signature.error_class == "path_missing")
        .unwrap();
    assert!(signature.environmental);
    assert!(signature.target.starts_with("path:"));
    assert!(!signature
        .example
        .contains(&target.to_string_lossy().to_string()));

    assert_eq!(
        call_named(
            &daemon,
            &session,
            "signature_reader",
            json!({"path": unrelated.to_string_lossy()}),
        )
        .await
        .unwrap(),
        "unrelated"
    );
    assert_eq!(
        store
            .list_failure_signatures()
            .unwrap()
            .iter()
            .find(|current| current.id == signature.id)
            .unwrap()
            .status,
        "active"
    );

    assert_eq!(
        call_named(
            &daemon,
            &session,
            "signature_reader",
            json!({"path": target.to_string_lossy(), "noop": true}),
        )
        .await
        .unwrap(),
        "no-op"
    );
    assert_eq!(
        store
            .list_failure_signatures()
            .unwrap()
            .iter()
            .find(|current| current.id == signature.id)
            .unwrap()
            .status,
        "active"
    );

    assert!(call_named(
        &daemon,
        &session,
        "signature_reader",
        json!({"path": target.to_string_lossy()}),
    )
    .await
    .is_err());
    assert_eq!(
        store
            .list_failure_signatures()
            .unwrap()
            .iter()
            .find(|current| current.id == signature.id)
            .unwrap()
            .status,
        "active"
    );

    std::fs::write(&target, "recovered").unwrap();
    assert_eq!(
        call_named(
            &daemon,
            &session,
            "signature_reader",
            json!({"path": target.to_string_lossy()}),
        )
        .await
        .unwrap(),
        "recovered"
    );
    let recovered = store
        .list_failure_signatures()
        .unwrap()
        .into_iter()
        .find(|current| current.id == signature.id)
        .unwrap();
    assert_eq!(recovered.status, "cleared");
    let history = store
        .failure_signature_invocations(&signature.id, None)
        .unwrap()
        .invocations;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.outcome == "recovery")
            .count(),
        1
    );
}

#[tokio::test]
async fn successful_filesystem_observations_recover_before_unrelated_failure_only() {
    let paths = temp_paths("signature-partial-recovery");
    let directory = paths.data_dir.parent().unwrap().join("project");
    std::fs::create_dir_all(&directory).unwrap();
    let unrelated_failure = directory.join("unrelated-failure.txt");
    let repeated_failure = directory.join("repeated-failure.txt");
    std::fs::write(&unrelated_failure, "read then fail").unwrap();
    std::fs::write(&repeated_failure, "read then fail again").unwrap();
    seed_signature_reader(&paths, &directory);

    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let store = Store::open(&paths.db_file()).unwrap();
    let session = store.create_session(None).unwrap().id;
    let (tool, _) = store.get_tool_by_name("signature_reader").unwrap().unwrap();
    let record_missing = |path: &std::path::Path| {
        let existing = store
            .list_failure_signatures()
            .unwrap()
            .into_iter()
            .map(|signature| signature.id)
            .collect::<Vec<_>>();
        store
            .record_invocation(
                &tool.id,
                1,
                Some(&session),
                None,
                None,
                "failure",
                "",
                "{}",
                "",
                &format!("ENOENT: open {}", path.display()),
                1,
                100,
            )
            .unwrap();
        store
            .list_failure_signatures()
            .unwrap()
            .into_iter()
            .find(|signature| !existing.contains(&signature.id))
            .unwrap()
            .id
    };
    let unrelated_signature = record_missing(&unrelated_failure);
    let repeated_signature = record_missing(&repeated_failure);

    let error = call_named(
        &daemon,
        &session,
        "signature_reader",
        json!({
            "path": unrelated_failure.to_string_lossy(),
            "failAfterRead": "unrelated",
        }),
    )
    .await
    .unwrap_err();
    assert!(error.contains("later unrelated failure"), "{error}");
    let signatures = store.list_failure_signatures().unwrap();
    assert_eq!(
        signatures
            .iter()
            .find(|signature| signature.id == unrelated_signature)
            .unwrap()
            .status,
        "cleared"
    );
    assert_eq!(
        signatures
            .iter()
            .find(|signature| signature.id == repeated_signature)
            .unwrap()
            .status,
        "active"
    );

    assert!(call_named(
        &daemon,
        &session,
        "signature_reader",
        json!({
            "path": repeated_failure.to_string_lossy(),
            "failAfterRead": "same-target",
        }),
    )
    .await
    .is_err());
    assert_eq!(
        store
            .list_failure_signatures()
            .unwrap()
            .iter()
            .find(|signature| signature.id == repeated_signature)
            .unwrap()
            .status,
        "active"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn enriched_http_failures_group_across_tools_and_sessions_without_context_leaks() {
    let paths = temp_paths("signature-http-grouping");
    seed_signature_fetchers(&paths);
    let (base, server) = forbidden_fixture().await;

    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let store = Store::open(&paths.db_file()).unwrap();
    let session_a = store.create_session(None).unwrap().id;
    let session_b = store.create_session(None).unwrap().id;
    let error_a = call_named(
        &daemon,
        &session_a,
        "failure_fetch_a",
        json!({
            "request": "a9bc1111",
            "url": format!("{base}/denied?request=a9bc1111"),
        }),
    )
    .await
    .unwrap_err();
    let error_b = call_named(
        &daemon,
        &session_b,
        "failure_fetch_b",
        json!({
            "request": "b9bc2222",
            "url": format!("{base}/denied?request=b9bc2222"),
        }),
    )
    .await
    .unwrap_err();
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("HTTP fixture did not receive both requests")
        .unwrap();

    assert!(error_a.contains("input:"));
    assert!(error_a.contains("a9bc1111"));
    assert!(error_a.contains("fetch(i.url)"));
    assert!(error_b.contains("input:"));
    assert!(error_b.contains("b9bc2222"));
    assert!(error_b.contains("fetch(i.url)"));

    let signatures = store.list_failure_signatures().unwrap();
    assert_eq!(signatures.len(), 1, "{signatures:#?}");
    let signature = &signatures[0];
    assert_eq!(signature.error_class, "http_403");
    assert_eq!(signature.target, "127.0.0.1");
    assert_eq!(signature.failures, 2);
    assert_eq!(signature.affected_tools.len(), 2);
    assert_eq!(signature.affected_sessions.len(), 2);
    for secret in [
        "a9bc1111",
        "b9bc2222",
        "input:",
        "fetch(i.url)",
        "Tool call chain:",
    ] {
        assert!(!signature.message_template.contains(secret));
        assert!(!signature.example.contains(secret));
    }
    let history = store
        .failure_signature_invocations(&signature.id, None)
        .unwrap()
        .invocations;
    assert_eq!(history.len(), 2);
    assert!(history.iter().all(|event| {
        !event.error.contains("a9bc1111")
            && !event.error.contains("b9bc2222")
            && !event.error.contains("fetch(i.url)")
    }));
}

#[test]
fn prompt_and_evals_push_generic_tools() {
    assert!(SYSTEM_PROMPT.contains("Make Tools generic"));
    assert!(SYSTEM_PROMPT.contains("fs:read:$input.path"));
    assert!(scenario_cases().iter().any(|c| c.name == "generic_tools"));
}

#[test]
fn prompt_says_when_to_wrap_mcp_tools() {
    assert!(SYSTEM_PROMPT.contains("mcp:<server>"));
    assert!(SYSTEM_PROMPT.contains("only forwards one MCP call unchanged"));
}
