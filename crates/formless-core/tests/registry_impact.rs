use formless_core::{Config, Paths, Store};
use formless_protocol::{RegistryImpactAction, RegistryImpactTarget, Request};
use formless_runtime::Capabilities;
use std::sync::Arc;

fn fixture_paths(label: &str) -> (std::path::PathBuf, Paths) {
    let root = std::env::temp_dir().join(format!(
        "fl-registry-impact-{label}-{}",
        uuid::Uuid::new_v4()
    ));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    Config::default().save(&paths).unwrap();
    (root, paths)
}

fn tool(store: &Store, name: &str, code: &str) -> formless_protocol::ToolInfo {
    store
        .create_tool_version(
            name,
            "fixture",
            "{}",
            "{}",
            code,
            &Capabilities::default(),
            64,
            "fixture",
        )
        .unwrap()
        .0
}

#[tokio::test]
async fn tool_preview_keeps_loadable_module_dependencies_after_interrupted_deletion() {
    let (root, paths) = fixture_paths("interrupted-module-deletion");
    let store = Store::open(&paths.db_file()).unwrap();
    let target = tool(&store, "target", "function run() { return true; }");
    store
        .create_module_version("abandoned", "fixture", "module.exports = 1;", "fixture")
        .unwrap();
    let (orphan, missing_version) = store
        .create_module_version("abandoned", "fixture", "module.exports = 2;", "fixture")
        .unwrap();
    store
        .create_module_version(
            "wrapper",
            "fixture",
            "module.exports = () => tools.call('target', {});",
            "fixture",
        )
        .unwrap();
    let caller = tool(
        &store,
        "caller",
        "function run() { return requireModule('wrapper')(); }",
    );
    let conn = rusqlite::Connection::open(paths.db_file()).unwrap();
    conn.execute(
        "DELETE FROM module_versions WHERE module_id=?1",
        [&orphan.id],
    )
    .unwrap();
    assert!(store.list_module_code().is_err());

    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths).unwrap());
    let preview = daemon
        .handle(Request::PreviewRegistryImpact {
            id: target.id.clone(),
            target: RegistryImpactTarget::Tool,
            action: RegistryImpactAction::Retire,
        })
        .await
        .unwrap();
    let dependents = preview["dependents"].as_array().unwrap();
    assert_eq!(dependents.len(), 1);
    assert_eq!(dependents[0]["id"], caller.id);
    assert_eq!(preview["module_sources_incomplete"], true);
    assert!(!preview.to_string().contains("abandoned"));
    for request in [
        Request::RetireTool {
            id: target.id.clone(),
        },
        Request::PurgeTool {
            id: target.id.clone(),
        },
        Request::SetToolDisabled {
            id: target.id.clone(),
            disabled: true,
        },
        Request::RollbackTool {
            id: target.id.clone(),
            version: 1,
        },
        Request::RollbackModule {
            id: orphan.id.clone(),
            version: 1,
        },
        Request::DeleteModule {
            id: orphan.id.clone(),
        },
    ] {
        let error = daemon.handle(request).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            formless_protocol::RegistryImpactPreview::INCOMPLETE_WARNING
        );
    }
    let unchanged = store.get_tool_by_name("target").unwrap().unwrap().0;
    assert!(!unchanged.retired && !unchanged.disabled);
    assert!(store.get_module_by_name("abandoned").is_err());
    let detail = daemon
        .handle(Request::GetModule {
            id: orphan.id.clone(),
            versions: formless_protocol::RegistryVersions::All,
        })
        .await
        .unwrap();
    assert_eq!(detail["module"]["current_version"], missing_version);
    assert_eq!(detail["current_source_missing"], true);
    assert!(detail["versions"].as_array().unwrap().is_empty());
    assert!(store
        .create_module_version("abandoned", "fixture", "module.exports = 3;", "agent")
        .is_err());
    assert!(store.module_versions(&orphan.id).unwrap().is_empty());

    for request in [
        Request::UpdateModuleCode {
            id: orphan.id.clone(),
            code: "module.exports = 3;".into(),
        },
        Request::RecoverMissingModuleSource {
            id: orphan.name.clone(),
            expected_current_version: missing_version,
            code: "module.exports = 3;".into(),
        },
        Request::RecoverMissingModuleSource {
            id: orphan.id.clone(),
            expected_current_version: missing_version - 1,
            code: "module.exports = 3;".into(),
        },
    ] {
        assert!(daemon.handle(request).await.is_err());
    }
    let save = |code: &str| Request::RecoverMissingModuleSource {
        id: orphan.id.clone(),
        expected_current_version: missing_version,
        code: code.into(),
    };
    let blank = daemon.handle(save("   ")).await.unwrap_err();
    assert!(blank.to_string().contains("replacement source is required"));
    let bad = daemon.handle(save("module.exports = {")).await.unwrap_err();
    assert!(bad.to_string().contains("syntax check failed"));
    let bad = daemon
        .handle(save("module.exports = requireModule('missing_module');"))
        .await
        .unwrap_err();
    assert!(bad.to_string().contains("module smoke test failed"));
    assert!(store.module_versions(&orphan.id).unwrap().is_empty());

    let code = "module.exports = requireModule('wrapper');";
    let saved = daemon.handle(save(code)).await.unwrap();
    assert_eq!(saved["version"], missing_version + 1);
    assert!(daemon.handle(save(code)).await.is_err());
    let audit = store.recent_audit(Some("module.recover"), 2).unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, "user");
    assert_eq!(audit[0].1, "module.recover");
    assert_eq!(audit[0].2, "abandoned: missing v2 replaced by v3");
    let (repaired, source) = store.get_module_by_name("abandoned").unwrap().unwrap();
    assert_eq!(repaired.id, orphan.id);
    assert!(!repaired.retired);
    assert_eq!(source, code);
    let versions = store.module_versions(&orphan.id).unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].0, missing_version + 1);

    let preview = daemon
        .handle(Request::PreviewRegistryImpact {
            id: target.id.clone(),
            target: RegistryImpactTarget::Tool,
            action: RegistryImpactAction::Retire,
        })
        .await
        .unwrap();
    assert!(preview.get("module_sources_incomplete").is_none());
    assert_eq!(preview["dependents"][0]["id"], caller.id);
    daemon
        .handle(Request::RetireTool { id: target.id })
        .await
        .unwrap();

    conn.execute("UPDATE modules SET retired=1 WHERE id=?1", [&orphan.id])
        .unwrap();
    conn.execute(
        "DELETE FROM module_versions WHERE module_id=?1",
        [&orphan.id],
    )
    .unwrap();
    let refused = daemon
        .handle(save("module.exports = 4;"))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("a retired module"));
    assert!(store.find_module(&orphan.id).unwrap().unwrap().retired);
    assert!(store.module_versions(&orphan.id).unwrap().is_empty());
    drop(conn);
    drop(daemon);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_preview_covers_transitive_calls_sessions_invocations_and_store_without_mutation() {
    let (root, paths) = fixture_paths("tool");
    let store = Store::open(&paths.db_file()).unwrap();
    let a = tool(&store, "a", "function run() { return 'a'; }");
    for (name, code) in [
        ("outer", "module.exports = requireModule('INNER');"),
        (
            "inner",
            "const outer = modules.load('outer'); module.exports = () => tools.call('a', {});",
        ),
        (
            "shared_data",
            "module.exports = () => store.get('k', {ns: 'team' /*literal*/});",
        ),
    ] {
        store
            .create_module_version(name, "fixture", code, "fixture")
            .unwrap();
    }
    tool(
        &store,
        "other_user",
        "function run() { return modules.load('shared_data')(); }",
    );
    let b = tool(
        &store,
        "b",
        r#"function run() { requireModule('outer')(); store.get('k', {ns: 'computed' /*dynamic*/ + '_suffix'}); return requireModule('shared_data')(); }"#,
    );
    tool(
        &store,
        "c",
        "function run() { return tools.call('b', {}); }",
    );
    let listed = store.create_session(Some("listed fixture".into())).unwrap();
    let invoked = store
        .create_session(Some("invoked only fixture".into()))
        .unwrap();
    let global_pin = store
        .create_session(Some("global pin fixture".into()))
        .unwrap();
    store
        .load_session_tools(&listed.id, &[a.id.clone(), b.id.clone()], "found")
        .unwrap();
    store.set_tool_pinned(&b.id, true).unwrap();
    store
        .kv_set(
            &format!("tool:{}", a.id),
            "local",
            &serde_json::json!("opaque-fixture-value"),
        )
        .unwrap();
    store
        .kv_set(
            "shared:team",
            "shared-key",
            &serde_json::json!("opaque-fixture-value"),
        )
        .unwrap();

    store
        .kv_set("shared:computed", "k", &serde_json::json!(1))
        .unwrap();

    let parent = store
        .start_invocation(&b.id, 1, Some(&invoked.id), None, None, "{}")
        .unwrap();
    store
        .start_invocation(&a.id, 1, Some(&listed.id), None, Some(&parent), "{}")
        .unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let result = daemon
        .handle(Request::PreviewRegistryImpact {
            id: a.id.clone(),
            target: RegistryImpactTarget::Tool,
            action: RegistryImpactAction::Purge,
        })
        .await
        .unwrap();

    let dependents = result["dependents"].as_array().unwrap();
    assert!(result.get("module_sources_incomplete").is_none());
    let names = dependents
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    let mut names = names;
    names.sort();
    assert_eq!(names, ["b", "c"]);
    let b_impact = dependents.iter().find(|item| item["name"] == "b").unwrap();
    assert_eq!(b_impact["paths"][0], serde_json::json!(["b", "a"]));
    assert_eq!(
        b_impact["derived_from"],
        serde_json::json!(["code_reference", "recorded_invocation"])
    );
    assert_eq!(
        b_impact["path_provenance"][0],
        serde_json::json!([["code_reference", "recorded_invocation"]])
    );
    assert_eq!(
        dependents.iter().find(|item| item["name"] == "c").unwrap()["paths"][0],
        serde_json::json!(["c", "b", "a"])
    );
    assert_eq!(
        dependents.iter().find(|item| item["name"] == "c").unwrap()["path_provenance"][0],
        serde_json::json!([
            ["code_reference"],
            ["code_reference", "recorded_invocation"]
        ])
    );

    let sessions = result["sessions"].as_array().unwrap();
    assert_eq!(
        sessions
            .iter()
            .find(|entry| entry["id"] == invoked.id)
            .unwrap()["listed_tools"],
        serde_json::json!(["b"])
    );
    let listed_impact = sessions
        .iter()
        .find(|session| session["id"] == listed.id)
        .unwrap();
    assert_eq!(listed_impact["listed_tools"], serde_json::json!(["a", "b"]));
    assert_eq!(listed_impact["pinned_tools"], serde_json::json!(["b"]));
    let global_pin_impact = sessions
        .iter()
        .find(|session| session["id"] == global_pin.id)
        .unwrap();
    assert_eq!(global_pin_impact["listed_tools"], serde_json::json!(["b"]));
    assert_eq!(global_pin_impact["pinned_tools"], serde_json::json!(["b"]));

    let invocations = result["recent_invocations"].as_array().unwrap();
    assert_eq!(
        invocations
            .iter()
            .map(|entry| (
                entry["tool"].as_str().unwrap(),
                entry["count"].as_i64().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("a", 1), ("b", 1), ("c", 0)]
    );
    let namespaces = result["store_namespaces"].as_array().unwrap();
    let own = namespaces
        .iter()
        .find(|namespace| namespace["name"] == format!("tool:{}", a.id))
        .unwrap();
    assert_eq!(own["key_count"], 1);
    assert_eq!(own["bytes"], 27);
    assert_eq!(own["deleted"], true);
    let shared = namespaces
        .iter()
        .find(|namespace| namespace["name"] == "shared:team")
        .unwrap();
    assert_eq!(shared["used_by"], serde_json::json!(["b", "other_user"]));
    assert!(namespaces.iter().all(|ns| ns["name"] != "shared:computed"));
    assert_eq!(shared["bytes"], 32);
    assert_eq!(shared["deleted"], false);
    let serialized = result.to_string();
    assert!(!serialized.contains("shared-key"));
    assert!(!serialized.contains("opaque-fixture-value"));
    assert_eq!(
        store.kv_get(&format!("tool:{}", a.id), "local").unwrap(),
        Some(serde_json::json!("opaque-fixture-value"))
    );
    assert_eq!(store.get_tool_by_name("a").unwrap().unwrap().0.name, "a");
    assert_eq!(store.get_tool_by_name("b").unwrap().unwrap().0.name, "b");
    drop(daemon);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_dependency_path_selection_is_stable_and_preserves_each_edge_source() {
    let (root, paths) = fixture_paths("diamond");
    let store = Store::open(&paths.db_file()).unwrap();
    let target = tool(&store, "target", "function run() { return 'target'; }");
    let alpha = tool(&store, "alpha", "function run() { return 'alpha'; }");
    tool(
        &store,
        "beta",
        "function run() { return tools.call('target' /* fixture target */, {}); }",
    );
    tool(
        &store,
        "consumer",
        "function run() { tools.call('beta', {}); return tools.call('alpha', {}); }",
    );
    let session = store
        .create_session(Some("diamond fixture".into()))
        .unwrap();
    let parent = store
        .start_invocation(&alpha.id, 1, Some(&session.id), None, None, "{}")
        .unwrap();
    store
        .start_invocation(&target.id, 1, Some(&session.id), None, Some(&parent), "{}")
        .unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());

    for _ in 0..5 {
        let result = daemon
            .handle(Request::PreviewRegistryImpact {
                id: target.id.clone(),
                target: RegistryImpactTarget::Tool,
                action: RegistryImpactAction::Retire,
            })
            .await
            .unwrap();
        let dependents = result["dependents"].as_array().unwrap();
        let beta = dependents
            .iter()
            .find(|item| item["name"] == "beta")
            .unwrap();
        assert_eq!(beta["paths"][0], serde_json::json!(["beta", "target"]));
        let consumer = dependents
            .iter()
            .find(|item| item["name"] == "consumer")
            .unwrap();
        assert_eq!(
            consumer["paths"][0],
            serde_json::json!(["consumer", "alpha", "target"])
        );
        assert_eq!(
            consumer["path_provenance"][0],
            serde_json::json!([["code_reference"], ["recorded_invocation"]])
        );
        assert_eq!(
            consumer["derived_from"],
            serde_json::json!(["code_reference", "recorded_invocation"])
        );
    }

    drop(daemon);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn module_preview_finds_historical_tool_versions_and_is_read_only() {
    let (root, paths) = fixture_paths("module");
    let store = Store::open(&paths.db_file()).unwrap();
    let (module, _) = store
        .create_module_version("text_utils", "fixture", "module.exports = {};", "fixture")
        .unwrap();
    store
        .create_module_version(
            "wrapper",
            "fixture wrapper",
            "module.exports = modules.load( 'text_utils' /* wrapped */);",
            "fixture",
        )
        .unwrap();
    tool(
        &store,
        "wrapper_user",
        "function run() { return modules.load('wrapper'); }",
    );
    tool(
        &store,
        "wrapper_caller",
        "function run() { return tools.call('wrapper_user', {}); }",
    );
    tool(
        &store,
        "computed_module_user",
        "function run() { return modules.load('text_utils' + '_csv'); }",
    );
    let user = tool(
        &store,
        "module_user",
        "function run() { return requireModule('text_utils').read(); }",
    );
    store
        .create_tool_version(
            "module_user",
            "fixture",
            "{}",
            "{}",
            "function run() { return 'new current version'; }",
            &Capabilities::default(),
            64,
            "fixture",
        )
        .unwrap();
    let session = store.create_session(Some("module fixture".into())).unwrap();
    store
        .load_session_tools(&session.id, std::slice::from_ref(&user.id), "found")
        .unwrap();
    assert_eq!(
        store.module_dependents("text_utils").unwrap(),
        ["computed_module_user"]
    );
    assert_eq!(
        store.module_dependents("wrapper").unwrap(),
        ["wrapper_user"]
    );
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());

    for action in [RegistryImpactAction::Delete, RegistryImpactAction::Rollback] {
        let result = daemon
            .handle(Request::PreviewRegistryImpact {
                id: module.id.clone(),
                target: RegistryImpactTarget::Module,
                action,
            })
            .await
            .unwrap();
        assert_eq!(result["dependents"][0]["name"], "module_user");
        assert_eq!(result["dependents"][0]["versions"], serde_json::json!([1]));
        assert_eq!(
            result["dependents"][1]["paths"][0],
            serde_json::json!(["wrapper_caller", "wrapper_user", "wrapper", "text_utils"])
        );
        assert_eq!(result["sessions"][0]["id"], session.id);
        assert_eq!(
            store.find_module(&module.id).unwrap().unwrap().name,
            "text_utils"
        );
        assert_eq!(
            store
                .get_tool_by_name("module_user")
                .unwrap()
                .unwrap()
                .0
                .current_version,
            2
        );
    }

    drop(daemon);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}
