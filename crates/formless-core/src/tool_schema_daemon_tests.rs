//! Actual agent save/read surfaces: private profile and owned HTTP tripwire only.
use super::*;

#[tokio::test]
async fn create_and_test_tool_reject_non_object_input_schemas() {
    let env = crate::credential_env::EnvGuard::isolated();
    env.remove("FORMLESS_BASE_URL");
    env.remove("FORMLESS_MODEL");
    env.remove("FORMLESS_SECURE");
    let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    http.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/v1", http.local_addr().unwrap());
    let root = std::env::temp_dir().join(format!("formless-schema-shape-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut config = Config::default();
    config.provider.base_url = endpoint.clone();
    config.provider.model = "private-no-provider".into();
    config.provider.auto_test_models = false;
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let cfg = daemon.config().unwrap();
    assert_eq!(cfg.provider.base_url, endpoint);
    let session = daemon.with_store(|st| st.create_session(None)).unwrap().id;
    let cancel = Arc::new(AtomicBool::new(false));

    for (name, schema) in [
        ("schema_string", json!({"type": "string"})),
        (
            "schema_array",
            json!({"type": "array", "items": {"type": "string"}}),
        ),
        (
            "schema_any_of_scalars",
            json!({"anyOf": [{"type": "string"}, {"type": "array"}]}),
        ),
    ] {
        let args = json!({
            "name": name,
            "description": "private schema fixture",
            "input_schema": schema,
            "output_schema": {},
            "implementation_js": "function run(input){return input;}",
            "capabilities": [],
            "memory_mb": 64,
        });
        let create_error = daemon
            .create_tool_impl(&args, &cfg, &cancel)
            .await
            .unwrap_err();
        assert!(
            create_error
                .to_string()
                .contains("must describe object inputs"),
            "{create_error:#}"
        );
        assert!(
            create_error
                .to_string()
                .contains("provider function parameters"),
            "{create_error:#}"
        );
        let test_error = daemon
            .test_tool_impl(
                &session,
                "private-schema-run",
                &args,
                &cfg,
                &cancel,
                &tokio_util::sync::CancellationToken::new(),
                0,
                Arc::new(crate::invocation_progress::InvocationProgress::default()),
            )
            .await
            .unwrap_err();
        assert!(
            test_error
                .to_string()
                .contains("must describe object inputs"),
            "{test_error:#}"
        );
        assert!(
            test_error
                .to_string()
                .contains("provider function parameters"),
            "{test_error:#}"
        );
        assert!(daemon
            .with_store(|st| st.get_tool_by_name(name))
            .unwrap()
            .is_none());
    }

    daemon
        .with_store(|st| {
            st.create_tool_version(
                "stored_schema_string_tool",
                "private legacy schema fixture",
                r#"{"type":"string"}"#,
                "{}",
                "function run(input){return input;}",
                &Capabilities::default(),
                64,
                "agent",
            )?;
            Ok(())
        })
        .unwrap();
    let stored_error = daemon
        .test_tool_impl(
            &session,
            "private-schema-run",
            &json!({"name": "stored_schema_string_tool", "input": {}}),
            &cfg,
            &cancel,
            &tokio_util::sync::CancellationToken::new(),
            0,
            Arc::new(crate::invocation_progress::InvocationProgress::default()),
        )
        .await
        .unwrap_err();
    assert!(
        stored_error
            .to_string()
            .contains("provider function parameters"),
        "{stored_error:#}"
    );
    assert_eq!(
        http.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "schema rejection must not contact a provider"
    );
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_object_input_schemas_are_omitted_from_provider_definitions() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root =
        std::env::temp_dir().join(format!("formless-legacy-schema-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut config = Config::default();
    config.provider.base_url = "http://127.0.0.1:9/v1".into();
    config.provider.model = "private-unused".into();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = std::sync::Arc::new(Daemon::new(paths).unwrap());
    let (fresh_session, pinned_session, inactive_session) = daemon
        .with_store(|st| {
            let fresh_session = st.create_session(None)?.id;
            let pinned_session = st.create_session(None)?.id;
            let inactive_session = st.create_session(None)?.id;
            let (tool, version) = st.create_tool_version(
                "legacy_string_input",
                "private invalid schema fixture",
                r#"{"type":"string"}"#,
                "{}",
                "function run(input){return input;}",
                &Capabilities::default(),
                64,
                "agent",
            )?;
            let (_valid_tool, _) = st.create_tool_version(
                "legacy_object_input",
                "private valid schema fixture",
                r#"{"type":"object","properties":{"value":{"type":"string"}}}"#,
                "{}",
                "function run(input){return input;}",
                &Capabilities::default(),
                64,
                "agent",
            )?;
            let (inactive_tool, inactive_version) = st.create_tool_version(
                "legacy_inactive_array_input",
                "private invalid inactive schema fixture",
                r#"{"type":"array","items":{"type":"string"}}"#,
                "{}",
                "function run(input){return input;}",
                &Capabilities::default(),
                64,
                "agent",
            )?;
            let definition = json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": "private invalid schema fixture",
                    "parameters": {"type": "string"}
                }
            });
            let inactive_definition = json!({
                "type": "function",
                "function": {
                    "name": inactive_tool.name,
                    "description": "private invalid inactive schema fixture",
                    "parameters": {"type": "array", "items": {"type": "string"}}
                }
            });
            st.load_session_tools(&pinned_session, std::slice::from_ref(&tool.id), "found")?;
            st.pin_definition(&pinned_session, &tool.id, version, &definition.to_string())?;
            st.load_session_tools(
                &inactive_session,
                std::slice::from_ref(&inactive_tool.id),
                "found",
            )?;
            st.pin_definition(
                &inactive_session,
                &inactive_tool.id,
                inactive_version,
                &inactive_definition.to_string(),
            )?;
            st.set_tool_retired(&inactive_tool.id, true)?;
            Ok((fresh_session, pinned_session, inactive_session))
        })
        .unwrap();

    for session in [fresh_session, pinned_session, inactive_session] {
        let definitions = daemon
            .with_store(|st| toolreg::tool_definitions(st, Some(&session), 100))
            .unwrap();
        assert!(
            definitions.iter().all(|definition| {
                definition["function"]["name"].as_str() != Some("legacy_string_input")
            }),
            "invalid legacy Tool was listed: {definitions:?}"
        );
        assert!(
            definitions.iter().any(|definition| {
                definition["function"]["name"].as_str() == Some("legacy_object_input")
            }),
            "valid legacy Tool was omitted: {definitions:?}"
        );
        assert!(
            definitions.iter().all(|definition| {
                definition["function"]["name"].as_str() != Some("legacy_inactive_array_input")
            }),
            "invalid inactive pinned Tool was listed: {definitions:?}"
        );
    }
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_retire_tool_previews_dependents_and_requires_confirmation() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!(
        "formless-agent-retire-impact-{}",
        uuid::Uuid::new_v4()
    ));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let (session_id, run_id, target_id, caller_id) = daemon
        .with_store(|st| {
            let (target, _) = st.create_tool_version(
                "target",
                "fixture target",
                r#"{"type":"object"}"#,
                "{}",
                "function run() { return 'target'; }",
                &Capabilities::default(),
                64,
                "fixture",
            )?;
            let (caller, _) = st.create_tool_version(
                "caller",
                "fixture caller",
                r#"{"type":"object"}"#,
                "{}",
                "async function run() { return await tools.call('target', {}); }",
                &Capabilities::default(),
                64,
                "fixture",
            )?;
            let session = st.create_session(None)?.id;
            let unrelated = st
                .create_session(Some("unrelated private fixture".into()))?
                .id;
            st.load_session_tools(&unrelated, std::slice::from_ref(&target.id), "found")?;
            st.load_session_tools(&session, &[target.id.clone(), caller.id.clone()], "found")?;
            let run = st.create_run(&session)?;
            Ok((session, run, target.id, caller.id))
        })
        .unwrap();
    // Use the normal client path for the dependent, both before and after retirement.
    let run_caller = || Request::RunTool {
        id: caller_id.clone(),
        input: json!({}),
        session_id: session_id.clone(),
    };
    let before = daemon.handle(run_caller()).await.unwrap();
    assert_eq!(before["ok"], true, "{before}");
    assert_eq!(before["result"], "target");
    let full_preview = daemon
        .handle(Request::PreviewRegistryImpact {
            id: target_id,
            target: RegistryImpactTarget::Tool,
            action: RegistryImpactAction::Retire,
        })
        .await
        .unwrap();
    assert_eq!(full_preview["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(
        full_preview["dependents"][0]["derived_from"],
        json!(["code_reference", "recorded_invocation"])
    );
    let cfg = daemon.config().unwrap();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let denied = HashMap::new();
    let invalid_reason_call = ToolCall {
        id: "retire-invalid-reason".into(),
        name: toolreg::RETIRE_TOOL.into(),
        arguments: json!({"name":"target", "reason":"   ", "confirm":true}).to_string(),
    };
    let (invalid_reason_result, failed) = daemon
        .dispatch_call(
            &session_id,
            &run_id,
            &invalid_reason_call,
            &cfg,
            &cancel_flag,
            &cancel,
            &denied,
        )
        .await;
    assert!(failed, "{invalid_reason_result}");
    assert!(invalid_reason_result.contains("meaningful reason"));

    let direct_confirm_call = ToolCall {
        id: "retire-direct-confirm".into(),
        name: toolreg::RETIRE_TOOL.into(),
        arguments: json!({
            "name":"target",
            "reason":"fixture lifecycle preview",
            "confirm":true
        })
        .to_string(),
    };
    let (first_result, failed) = daemon
        .dispatch_call(
            &session_id,
            &run_id,
            &direct_confirm_call,
            &cfg,
            &cancel_flag,
            &cancel,
            &denied,
        )
        .await;
    assert!(!failed, "{first_result}");
    let first_result: Value = serde_json::from_str(&first_result).unwrap();
    assert_eq!(first_result["retired"], false);
    assert_eq!(first_result["requires_confirmation"], true);
    assert_eq!(first_result["dependent_count"], 1);
    let confirmation_token = first_result["confirmation_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(first_result["impact"]["dependents"][0]["name"], "caller");
    assert_eq!(first_result["impact"]["sessions"][0]["id"], session_id);
    assert_eq!(
        first_result["impact"]["sessions"].as_array().unwrap().len(),
        1
    );
    assert!(
        !daemon
            .with_store(|st| st.get_tool_by_name("target"))
            .unwrap()
            .unwrap()
            .0
            .retired
    );

    let retire_audit = || {
        daemon
            .with_store(|st| st.recent_audit(Some("tool.retire"), 2))
            .unwrap()
    };
    assert!(retire_audit().is_empty(), "a preview is not a retirement");

    let confirm_call = ToolCall {
        id: "retire-confirm".into(),
        name: toolreg::RETIRE_TOOL.into(),
        arguments: json!({
            "name":"target",
            "reason":"fixture lifecycle preview",
            "confirm":true,
            "confirmation_token":confirmation_token
        })
        .to_string(),
    };
    let (confirmed_result, failed) = daemon
        .dispatch_call(
            &session_id,
            &run_id,
            &confirm_call,
            &cfg,
            &cancel_flag,
            &cancel,
            &denied,
        )
        .await;
    assert!(!failed, "{confirmed_result}");
    let confirmed_result: Value = serde_json::from_str(&confirmed_result).unwrap();
    assert_eq!(confirmed_result["retired"], "target");
    assert!(
        daemon
            .with_store(|st| st.get_tool_by_name("target"))
            .unwrap()
            .unwrap()
            .0
            .retired
    );
    let records = retire_audit();
    assert_eq!(records.len(), 1);
    let (actor, action, detail, _) = &records[0];
    assert_eq!(actor, "agent");
    assert_eq!(action, "tool.retire");
    assert!(!detail.contains("confirmation_token"));
    assert!(!detail.contains(confirmation_token.as_str()));
    let payload = detail
        .strip_prefix("target: fixture lifecycle preview; impact=")
        .expect("audit includes the target and reason");
    assert_eq!(
        serde_json::from_str::<Value>(payload).unwrap(),
        full_preview
    );

    let after = daemon.handle(run_caller()).await.unwrap();
    assert_eq!(after["ok"], false, "{after}");
    let message = after["result"].as_str().unwrap();
    assert!(message.contains("tool 'target' is retired"), "{message}");
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_module_preview_stops_agent_retirement_and_clears_pending_review() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-impact-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let session = daemon
        .with_store(|st| {
            for (name, code) in [
                ("target", "function run() { return true; }"),
                (
                    "caller",
                    "function run() { return tools.call('target', {}); }",
                ),
            ] {
                st.create_tool_version(
                    name,
                    "fixture",
                    "{}",
                    "{}",
                    code,
                    &Capabilities::default(),
                    64,
                    "fixture",
                )?;
            }
            Ok(st.create_session(None)?.id)
        })
        .unwrap();
    let args = |name: &str| json!({"name":name, "reason":"fixture retirement review"});
    let (review, ok) = daemon
        .call_tool_direct_outcome(&session, toolreg::RETIRE_TOOL, args("target"))
        .await;
    assert!(ok, "{review}");
    assert_eq!(
        serde_json::from_str::<Value>(&review).unwrap()["requires_confirmation"],
        true
    );
    assert_eq!(daemon.retire_preview_confirmations.locked().len(), 1);

    // Model a saved module without a readable current version in this private profile.
    rusqlite::Connection::open(paths.db_file())
        .unwrap()
        .execute(
            "INSERT INTO modules(id,name,name_lower,created_at,updated_at)
             VALUES('m','unrelated_fixture','unrelated_fixture','fixture','fixture')",
            [],
        )
        .unwrap();
    // The target has a known caller, while the caller itself has none.
    for name in ["target", "caller"] {
        let (text, ok) = daemon
            .call_tool_direct_outcome(&session, toolreg::RETIRE_TOOL, args(name))
            .await;
        assert!(
            !ok && text.contains(RegistryImpactPreview::INCOMPLETE_WARNING),
            "{text}"
        );
        assert!(!text.contains("confirmation_token") && !text.contains("unrelated_fixture"));
        assert!(
            !daemon
                .with_store(|st| st.get_tool_by_name(name))
                .unwrap()
                .unwrap()
                .0
                .retired
        );
    }
    assert!(daemon.retire_preview_confirmations.locked().is_empty());
    assert!(daemon
        .with_store(|st| st.recent_audit(Some("tool.retire"), 1))
        .unwrap()
        .is_empty());
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn invalid_legacy_schema_does_not_consume_provider_filler_slots() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(None).unwrap();
    let invalid_tool_id = store
        .create_tool_version(
            "a_legacy_string_input",
            "legacy slot fixture",
            r#"{"type":"string"}"#,
            "{}",
            "function run(input){return input;}",
            &Capabilities::default(),
            64,
            "agent",
        )
        .unwrap()
        .0
        .id;
    store
        .create_tool_version(
            "z_legacy_object_input",
            "legacy slot fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(input){return input;}",
            &Capabilities::default(),
            64,
            "agent",
        )
        .unwrap();

    let _first = toolreg::tool_definitions(&store, Some(&session.id), 1).unwrap();
    let second = toolreg::tool_definitions(&store, Some(&session.id), 1).unwrap();
    assert!(
        second.iter().any(|definition| {
            definition["function"]["name"].as_str() == Some("z_legacy_object_input")
        }),
        "valid Tool stayed out of the frozen filler listing: {second:?}"
    );
    assert!(
        second.iter().all(|definition| {
            definition["function"]["name"].as_str() != Some("a_legacy_string_input")
        }),
        "invalid legacy Tool was listed: {second:?}"
    );

    let pre_frozen_session = store.create_session(None).unwrap();
    store
        .load_session_tools(
            &pre_frozen_session.id,
            std::slice::from_ref(&invalid_tool_id),
            "filler",
        )
        .unwrap();
    let membership_before = store.session_tool_ids(&pre_frozen_session.id).unwrap();
    let omitted = toolreg::tool_definitions(&store, Some(&pre_frozen_session.id), 1).unwrap();
    let membership_after_first = store.session_tool_ids(&pre_frozen_session.id).unwrap();
    let repeated = toolreg::tool_definitions(&store, Some(&pre_frozen_session.id), 1).unwrap();
    let membership_after_second = store.session_tool_ids(&pre_frozen_session.id).unwrap();
    assert!(
        omitted.iter().all(|definition| {
            definition["function"]["name"].as_str() != Some("a_legacy_string_input")
                && definition["function"]["name"].as_str() != Some("z_legacy_object_input")
        }),
        "frozen membership was backfilled after omission: {omitted:?}"
    );
    assert!(repeated.iter().all(|definition| {
        definition["function"]["name"].as_str() != Some("z_legacy_object_input")
    }));
    assert_eq!(membership_after_first, membership_before);
    assert_eq!(membership_after_second, membership_before);
}

#[test]
fn valid_frozen_snapshot_survives_incompatible_current_version() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(None).unwrap();
    let (tool, _) = store
        .create_tool_version(
            "a_snapshot_object_input",
            "snapshot fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(input){return input;}",
            &Capabilities::default(),
            64,
            "agent",
        )
        .unwrap();
    let first = toolreg::tool_definitions(&store, Some(&session.id), 1).unwrap();
    assert!(first
        .iter()
        .any(|definition| { definition["function"]["name"].as_str() == Some(&tool.name) }));

    store
        .create_tool_version_with_schema_policy(
            &tool.name,
            "snapshot fixture",
            r#"{"type":"string"}"#,
            "{}",
            "function run(input){return input;}",
            &Capabilities::default(),
            64,
            "agent",
            crate::tool_compatibility::SchemaWritePolicy::Agent {
                allow_breaking: true,
            },
        )
        .unwrap();

    let after_change = toolreg::tool_definitions(&store, Some(&session.id), 1).unwrap();
    let pinned = after_change
        .iter()
        .find(|definition| definition["function"]["name"].as_str() == Some(&tool.name));
    assert!(
        pinned.is_some(),
        "valid pinned snapshot was dropped: {after_change:?}"
    );
    assert_eq!(pinned.unwrap()["function"]["parameters"]["type"], "object");
}

#[test]
fn repaired_current_schema_does_not_replace_invalid_frozen_snapshot() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(None).unwrap();
    let (tool, version) = store
        .create_tool_version(
            "a_frozen_invalid_snapshot",
            "snapshot fixture",
            r#"{"type":"string"}"#,
            "{}",
            "function run(input){return input;}",
            &Capabilities::default(),
            64,
            "agent",
        )
        .unwrap();
    store
        .create_tool_version(
            "z_frozen_valid_candidate",
            "snapshot fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(input){return input;}",
            &Capabilities::default(),
            64,
            "agent",
        )
        .unwrap();
    store
        .load_session_tools(&session.id, std::slice::from_ref(&tool.id), "filler")
        .unwrap();
    let invalid_definition = json!({
        "type": "function",
        "function": {"name": tool.name, "description": "snapshot fixture", "parameters": {"type": "string"}}
    });
    store
        .pin_definition(
            &session.id,
            &tool.id,
            version,
            &invalid_definition.to_string(),
        )
        .unwrap();
    store
        .create_tool_version_with_schema_policy(
            "a_frozen_invalid_snapshot",
            "snapshot fixture",
            r#"{"type":"object"}"#,
            "{}",
            "function run(input){return input;}",
            &Capabilities::default(),
            64,
            "agent",
            crate::tool_compatibility::SchemaWritePolicy::Agent {
                allow_breaking: true,
            },
        )
        .unwrap();

    let membership = store.session_tool_ids(&session.id).unwrap();
    let first = toolreg::tool_definitions(&store, Some(&session.id), 1).unwrap();
    let second = toolreg::tool_definitions(&store, Some(&session.id), 1).unwrap();
    assert!(first.iter().chain(&second).all(|definition| {
        definition["function"]["name"].as_str() != Some("a_frozen_invalid_snapshot")
            && definition["function"]["name"].as_str() != Some("z_frozen_valid_candidate")
    }));
    assert_eq!(store.session_tool_ids(&session.id).unwrap(), membership);
}

#[test]
fn find_tools_does_not_claim_incompatible_legacy_tools_are_callable() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("formless-find-schema-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let daemon = Daemon::new(paths).unwrap();
    let session = daemon.with_store(|st| st.create_session(None)).unwrap().id;
    daemon
        .with_store(|st| {
            st.create_tool_version(
                "legacy_string_input",
                "legacy string lookup",
                r#"{"type":"string"}"#,
                "{}",
                "function run(input){return input;}",
                &Capabilities::default(),
                64,
                "agent",
            )?;
            st.create_tool_version(
                "legacy_object_input",
                "legacy_string_input migration match",
                r#"{"type":"object"}"#,
                "{}",
                "function run(input){return input;}",
                &Capabilities::default(),
                64,
                "agent",
            )?;
            Ok(())
        })
        .unwrap();

    let found: Value = serde_json::from_str(
        &daemon
            .find_tools_impl(
                &session,
                &json!({"query": "legacy_string_input", "limit": 1}),
            )
            .unwrap(),
    )
    .unwrap();
    let next_step = daemon
        .with_store(|st| toolreg::tool_definitions(st, Some(&session), 100))
        .unwrap();
    assert!(
        found["tools"]
            .as_array()
            .is_some_and(|tools| { tools.len() == 1 && tools[0]["name"] == "legacy_object_input" }),
        "find_tools did not skip the incompatible Tool and return the valid match: {found}"
    );
    assert!(
        next_step.iter().all(|definition| {
            definition["function"]["name"].as_str() != Some("legacy_string_input")
        }),
        "incompatible legacy Tool appeared in next-step definitions: {next_step:?}"
    );
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn preview_tool_code_classifies_legacy_input_schema_rejection() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root =
        std::env::temp_dir().join(format!("formless-preview-schema-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = std::sync::Arc::new(Daemon::new(paths).unwrap());
    let id = daemon
        .with_store(|st| {
            st.create_tool_version(
                "legacy_preview_schema",
                "legacy preview fixture",
                r#"{"type":"string"}"#,
                "{}",
                "function run(input){return input;}",
                &Capabilities::default(),
                64,
                "agent",
            )
            .map(|(info, _)| info.id)
        })
        .unwrap();
    let preview = daemon
        .handle(Request::PreviewToolCode {
            id: id.clone(),
            code: "function run(input){return input;}".into(),
        })
        .await
        .unwrap();
    assert_eq!(preview["stage"], "schema", "{preview}");
    assert!(preview["error"].as_str().unwrap().contains("input_schema"));
    daemon
        .handle(Request::UpdateToolSpec {
            id: id.clone(),
            expected_current_version: None,
            description: None,
            input_schema: Some(json!({"type": "object"})),
            output_schema: None,
        })
        .await
        .unwrap();
    let updated = daemon
        .handle(Request::UpdateToolCode {
            id,
            code: "function run(input){return input;}".into(),
        })
        .await
        .unwrap();
    assert_eq!(updated["tool"]["name"], "legacy_preview_schema");
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn schema_save_flag_is_required_despite_forged_author_and_reports_reach_reads() {
    let env = crate::credential_env::EnvGuard::isolated();
    env.remove("FORMLESS_BASE_URL");
    env.remove("FORMLESS_MODEL");
    env.remove("FORMLESS_SECURE");
    env.set("FORMLESS_API_KEY", "private-unused-schema-fixture");
    let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    http.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/v1", http.local_addr().unwrap());
    let root = std::env::temp_dir().join(format!("formless-schema-save-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut cfg = Config::default();
    cfg.provider.base_url = endpoint.clone();
    cfg.provider.model = "private-no-provider".into();
    cfg.provider.auto_test_models = false;
    cfg.naming.enabled = false;
    cfg.skills.auto_create = false;
    cfg.tools.approval_summaries = false;
    cfg.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let cfg = daemon.config().unwrap();
    assert_eq!(
        cfg.provider.base_url, endpoint,
        "fixture must use only its owned endpoint"
    );
    let session = daemon.with_store(|st| st.create_session(None)).unwrap().id;
    let old_input = json!({"type":"object","properties":{"x":{"type":"string"}},"required":["x"],"additionalProperties":false});
    let output = json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"],"additionalProperties":false});
    let code = "function run(i){return {value:i.x};}";
    let tool = daemon
        .with_store(|st| {
            st.create_tool_version(
                "schema_target",
                "private target",
                &old_input.to_string(),
                &output.to_string(),
                code,
                &Capabilities::default(),
                64,
                "agent",
            )
        })
        .unwrap()
        .0;
    let caller = daemon
        .with_store(|st| {
            st.create_tool_version(
                "schema_caller",
                "private caller",
                "{}",
                "{}",
                "async function run(i){return await tools.call('schema_target',i);}",
                &Capabilities::default(),
                64,
                "agent",
            )
        })
        .unwrap()
        .0;
    let mut args = json!({"name":"schema_target","description":"private target",
        "input_schema":{"type":"object","properties":{"x":{"type":"string"},"extra":{"type":"string"}},"required":["x","extra"],"additionalProperties":false},
        "output_schema":output,"implementation_js":code,"capabilities":[],"memory_mb":64,
        "author":"user","actor":"user"});
    let cancel = Arc::new(AtomicBool::new(false));
    let error = daemon
        .create_tool_impl(&args, &cfg, &cancel)
        .await
        .unwrap_err();
    let blocked = error
        .downcast_ref::<crate::tool_compatibility::SchemaChangeBlocked>()
        .unwrap();
    assert!(blocked.0.compatibility.is_breaking());
    assert!(blocked
        .0
        .affected_dependents
        .iter()
        .any(|d| d.id == caller.id && d.live));
    assert_eq!(
        daemon
            .with_store(|st| st.tool_detail(&tool.id))
            .unwrap()
            .unwrap()
            .versions
            .len(),
        1
    );
    assert_eq!(
        http.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    args["allow_breaking"] = json!("true");
    assert!(daemon
        .create_tool_impl(&args, &cfg, &cancel)
        .await
        .unwrap_err()
        .to_string()
        .contains("must be a boolean"));
    args["allow_breaking"] = json!(true);
    let (saved, change) = daemon.create_tool_impl(&args, &cfg, &cancel).await.unwrap();
    let id = change.tool_id;
    assert_eq!(id, tool.id);
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved["version"], 2);
    assert_eq!(saved["schema_compatibility"]["base_version"], 1);
    assert_eq!(
        saved["schema_compatibility"]["compatibility"]["verdict"],
        "breaking"
    );
    let read: Value = serde_json::from_str(
        &daemon
            .read_tool_impl(&session, &json!({"name":"schema_target","diff_from":1}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(read["schema_compatibility"]["base_version"], 1);
    assert_eq!(
        read["schema_compatibility"]["compatibility"]["verdict"],
        "breaking"
    );
    assert!(read["diff"]
        .as_str()
        .unwrap()
        .contains("schema_compatibility"));
    let detail = daemon
        .handle_inner(Request::get_tool(id.clone()))
        .await
        .unwrap();
    assert_eq!(
        detail["schema_compatibility"]["compatibility"]["verdict"],
        "breaking"
    );
    let diff = daemon
        .handle_inner(Request::DiffToolVersions { id, from: 1, to: 2 })
        .await
        .unwrap();
    assert_eq!(
        diff["schema_compatibility"]["compatibility"]["verdict"],
        "breaking"
    );
    assert!(diff["diff"]
        .as_str()
        .unwrap()
        .contains("schema_compatibility"));
    assert_eq!(
        http.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "save/read/diff must not contact a provider"
    );
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn tool_example_inputs_are_bounded_previews_on_detail_export_and_read_surfaces() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-example-cap-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut config = Config::default();
    config.provider.base_url = "http://127.0.0.1:9/v1".into();
    config.provider.model = "private-unused".into();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Daemon::new(paths).unwrap();
    let (session, tool) = daemon
        .with_store(|st| {
            let session = st.create_session(None)?.id;
            let (tool, _) = st.create_tool_version(
                "example_target",
                "private fixture",
                "{}",
                "{}",
                "function run(i){return i}",
                &Capabilities::default(),
                64,
                "agent",
            )?;
            assert!(st.tool_example(&tool.id)?.is_none());
            Ok((session, tool.id))
        })
        .unwrap();
    let exact = serde_json::to_string(&json!({"x":"a".repeat(3992)})).unwrap();
    assert_eq!(exact.len(), 4000);
    let multibyte = format!("{{\"x\":\"{}日\"}}", "a".repeat(3993));
    let clipped_multibyte = format!("{{\"x\":\"{}… (cut)", "a".repeat(3993));
    for (input, output, expected_input, expected_output) in [
        (
            r#"{"text":"ไทย"}"#.to_owned(),
            "{}".to_owned(),
            r#"{"text":"ไทย"}"#.to_owned(),
            "{}".to_owned(),
        ),
        (exact.clone(), "{}".into(), exact, "{}".into()),
        (
            "a".repeat(4001),
            "b".repeat(4001),
            format!("{}… (cut)", "a".repeat(4000)),
            format!("{}… (cut)", "b".repeat(4000)),
        ),
        (
            multibyte,
            "日".repeat(1340),
            clipped_multibyte,
            format!("{}… (cut)", "日".repeat(1333)),
        ),
    ] {
        let id = daemon
            .with_store(|st| {
                st.record_invocation(
                    &tool, 1, None, None, None, "success", "fixture", &input, &output, "", 1, 100,
                )
            })
            .unwrap();
        let conn = rusqlite::Connection::open(daemon.paths.db_file()).unwrap();
        conn.execute(
            "UPDATE invocations SET created_at='2026-01-01T00:00:00Z' WHERE tool_id=?1",
            [&tool],
        )
        .unwrap();
        // A later failure with the same timestamp cannot replace success.
        daemon
            .with_store(|st| {
                st.record_invocation(
                    &tool, 1, None, None, None, "failure", "fixture", "wrong", "wrong", "fixture",
                    1, 100,
                )
            })
            .unwrap();
        conn.execute(
            "UPDATE invocations SET created_at='2026-01-01T00:00:00Z' WHERE tool_id=?1",
            [&tool],
        )
        .unwrap();
        let example = daemon
            .with_reader(|st| st.tool_example(&tool))
            .unwrap()
            .unwrap();
        assert_eq!(example.input, expected_input);
        assert_eq!(example.output, expected_output);
        assert_eq!(example.created_at, "2026-01-01T00:00:00Z");
        assert_eq!(example.version, 1);
        for field in [&example.input, &example.output] {
            assert!(field.len() <= 4000 + "… (cut)".len());
            if field.ends_with("… (cut)") {
                assert_eq!(field.matches("… (cut)").count(), 1);
            }
        }
        let detail = daemon
            .with_reader(|st| st.tool_detail(&tool))
            .unwrap()
            .unwrap();
        assert_eq!(detail.example.unwrap(), example);
        let parse = |text: &str| serde_json::from_str::<Value>(text).unwrap_or(json!(text));
        let bundle = daemon.export_tool_bundle(&tool).unwrap().unwrap();
        let read: Value = serde_json::from_str(
            &daemon
                .read_tool_impl(&session, &json!({"name":"example_target"}))
                .unwrap(),
        )
        .unwrap();
        for value in [&bundle, &read] {
            assert_eq!(value["example"]["input"], parse(&expected_input));
            assert_eq!(value["example"]["output"], parse(&expected_output));
        }
        let stored: (String, String) = conn
            .query_row(
                "SELECT input,output FROM invocations WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            stored,
            (input, output),
            "presentation must not rewrite recorded calls"
        );
    }
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn read_tool_diff_from_names_the_invalid_argument_without_executing_tools() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-read-version-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut config = Config::default();
    config.provider.base_url = "http://127.0.0.1:9/v1".into();
    config.provider.model = "private-unused".into();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let daemon = Daemon::new(paths).unwrap();
    let name = "เครื่องมือ_日本語";
    let (session, id) = daemon
        .with_store(|st| {
            let session = st.create_session(None)?.id;
            let mut id = String::new();
            for code in ["function run(){return 1}", "function run(){return 2}"] {
                id = st
                    .create_tool_version(
                        name,
                        "private fixture",
                        "{}",
                        "{}",
                        code,
                        &Capabilities::default(),
                        64,
                        "agent",
                    )?
                    .0
                    .id;
            }
            Ok((session, id))
        })
        .unwrap();
    let missing = daemon
        .read_tool_impl(&session, &json!({"name":name,"diff_from":999}))
        .unwrap_err();
    assert_eq!(
        missing.to_string(),
        format!("diff_from: '{name}' has no version 999")
    );
    assert!(missing.downcast_ref::<RequestFailure>().is_some());
    let read = |args: Value| -> Value {
        serde_json::from_str(&daemon.read_tool_impl(&session, &args).unwrap()).unwrap()
    };
    let omitted = read(json!({"name":name}));
    assert_eq!(omitted["version"], 2);
    assert!(omitted["diff"].is_null());
    let expected = daemon
        .with_reader(|st| st.tool_version_schema_report(&id, 2))
        .unwrap();
    assert_eq!(
        omitted["schema_compatibility"],
        serde_json::to_value(expected).unwrap()
    );
    let detail = daemon
        .with_store(|st| st.tool_detail(&id))
        .unwrap()
        .unwrap();
    for from in [1, 2] {
        let result = read(json!({"name":name,"diff_from":from}));
        assert_eq!(result["name"], name);
        assert_eq!(
            result["diff"],
            crate::diff::version_diff(&detail.versions[(from - 1) as usize], &detail.versions[1])
        );
        let expected = daemon
            .with_reader(|st| {
                st.schema_change_report_from_version(
                    &id,
                    from,
                    &detail.versions[1].input_schema,
                    &detail.versions[1].output_schema,
                )
            })
            .unwrap();
        assert_eq!(
            result["schema_compatibility"],
            serde_json::to_value(expected).unwrap()
        );
    }
    let invalid_version = daemon
        .read_tool_impl(&session, &json!({"name":name,"version":999}))
        .unwrap_err();
    assert_eq!(
        invalid_version.to_string(),
        format!("'{name}' has no version 999")
    );
    assert_eq!(read(json!({"name":name})), omitted);
    assert_eq!(omitted["metrics"]["invocations"], 0);
    let conn = rusqlite::Connection::open(daemon.paths.db_file()).unwrap();
    conn.execute(
        "UPDATE tool_versions SET code=x'FF' WHERE tool_id=?1 AND version=1",
        [&id],
    )
    .unwrap();
    drop(conn);
    assert_eq!(
        read(json!({"name":name})),
        omitted,
        "only version labels and the selected source should be decoded"
    );
    for args in [
        json!({"name":name,"version":1}),
        json!({"name":name,"diff_from":1}),
    ] {
        assert!(daemon.read_tool_impl(&session, &args).is_err());
    }
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}
