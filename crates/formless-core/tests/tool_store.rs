//! Tool key-value store (SPEC §7.4 `store`): per-Tool and shared
//! namespaces, Capability-gated, size-capped, wiped on purge.

use formless_core::{Paths, Store};
use formless_runtime::Capabilities;
use std::sync::Arc;

#[test]
fn store_capabilities_parse_and_are_not_sensitive() {
    let c = Capabilities::parse(&["store".into(), "store:cache".into()]).unwrap();
    assert!(c.store && c.store_shared == ["cache"]);
    assert!(!c.is_sensitive(), "no approval needed");
    assert_eq!(c.to_specs(), ["store", "store:cache"]);
    let own = Capabilities::parse(&["store".into()]).unwrap();
    assert!(c.covers(&own) && !own.covers(&c));
    assert!(Capabilities::parse(&["store:bad/ns".into()]).is_err());
}

#[test]
fn kv_storage_caps() {
    let store = Store::open_in_memory().unwrap();
    store
        .kv_set("tool:a", "cursor", &serde_json::json!({"page": 3}))
        .unwrap();
    store
        .kv_set("tool:a", "cursor2", &serde_json::json!(1))
        .unwrap();
    store
        .kv_set("tool:a", "other", &serde_json::json!("x"))
        .unwrap();
    assert_eq!(
        store.kv_get("tool:a", "cursor").unwrap(),
        Some(serde_json::json!({"page": 3}))
    );
    assert_eq!(
        store.kv_get("tool:b", "cursor").unwrap(),
        None,
        "namespaces are separate"
    );
    assert_eq!(
        store.kv_list("tool:a", "cur").unwrap(),
        ["cursor", "cursor2"]
    );
    let big = serde_json::json!("x".repeat(70 * 1024));
    assert!(store.kv_set("tool:a", "big", &big).is_err(), "value cap");
    assert!(store.kv_delete("tool:a", "other").unwrap());
    assert!(!store.kv_delete("tool:a", "other").unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_keep_state_between_invocations() {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-kv-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-kv-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let sid = store.create_session(None).unwrap().id;
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let create = |name: &str, caps: serde_json::Value, js: &str| {
        serde_json::json!({
            "name": name, "description": "counts", "input_schema": {"type": "object"},
            "output_schema": {}, "implementation_js": js, "capabilities": caps
        })
    };
    let counter = "function run(){ const n = (store.get('n') || 0) + 1; store.set('n', n); store.set('shared', n, {ns: 'team'}); return {n}; }";
    let out = daemon
        .call_tool_direct(
            &sid,
            "create_tool",
            create(
                "counter",
                serde_json::json!(["store", "store:team"]),
                counter,
            ),
        )
        .await;
    assert!(out.contains("\"created\""), "{out}");
    for want in [1, 2, 3] {
        let r = daemon
            .call_tool_direct(&sid, "counter", serde_json::json!({}))
            .await;
        assert!(r.contains(&format!("\"n\":{want}")), "{r}");
    }
    // Another Tool reads the shared namespace, not counter's own.
    let reader = "function run(){ return {own: store.get('n'), shared: store.get('shared', {ns: 'team'})}; }";
    let refused = daemon
        .call_tool_direct(
            &sid,
            "create_tool",
            create("reader", serde_json::json!(["store:team"]), reader),
        )
        .await;
    assert!(
        refused.contains("store not declared"),
        "own store needs the store capability: {refused}"
    );
    let peek = "function run(){ return {shared: store.get('shared', {ns: 'team'})}; }";
    daemon
        .call_tool_direct(
            &sid,
            "create_tool",
            create("peek", serde_json::json!(["store:team"]), peek),
        )
        .await;
    let r = daemon
        .call_tool_direct(&sid, "peek", serde_json::json!({}))
        .await;
    assert!(r.contains("\"shared\":3"), "{r}");

    // Purging the Tool wipes its own namespace.
    let id = store.get_tool_by_name("counter").unwrap().unwrap().0.id;
    assert!(store.kv_get(&format!("tool:{id}"), "n").unwrap().is_some());
    store.purge_tool(&id).unwrap();
    assert!(store.kv_get(&format!("tool:{id}"), "n").unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_a_poisoned_cursor_preserves_tool_state_and_audits_the_clear() {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-poisoned-cursor-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-poisoned-cursor-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let sid = store.create_session(None).unwrap().id;
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let create = daemon
        .call_tool_direct(
            &sid,
            "create_tool",
            serde_json::json!({
                "name": "poisoned_cursor_fixture",
                "description": "local regression fixture",
                "input_schema": {"type": "object"},
                "output_schema": {},
                "implementation_js": "function run(){ if (store.get('cursor')) throw new Error('poisoned cursor'); return {ok:true}; }",
                "capabilities": ["store"]
            }),
        )
        .await;
    assert!(create.contains("\"created\""), "{create}");
    let id = store
        .get_tool_by_name("poisoned_cursor_fixture")
        .unwrap()
        .unwrap()
        .0
        .id;
    store
        .kv_set_by_tool(&format!("tool:{id}"), "cursor", &serde_json::json!({"next": "invalid"}), Some(&id))
        .unwrap();
    store
        .set_approval(&id, &Capabilities::parse(&["store".into()]).unwrap(), 64)
        .unwrap();

    for _ in 0..2 {
        let failed = daemon
            .call_tool_direct(&sid, "poisoned_cursor_fixture", serde_json::json!({}))
            .await;
        assert!(failed.contains("poisoned cursor"), "{failed}");
    }
    let before: serde_json::Value = daemon
        .handle(formless_protocol::Request::GetTool { id: id.clone() })
        .await
        .unwrap();
    assert_eq!(before["recent_calls"].as_array().unwrap().len(), 2);
    assert_eq!(before["metrics"]["failure"], 2);
    assert!(before["approval"].is_object());
    let code = before["versions"][0]["code"].as_str().unwrap().to_owned();

    let cleared = daemon
        .handle(formless_protocol::Request::ClearToolData {
            id: id.clone(),
            namespace: format!("tool:{id}"),
            acknowledge_shared: false,
        })
        .await
        .unwrap();
    assert_eq!(cleared["removed"], 1);
    assert!(store.kv_get(&format!("tool:{id}"), "cursor").unwrap().is_none());

    let recovered = daemon
        .call_tool_direct(&sid, "poisoned_cursor_fixture", serde_json::json!({}))
        .await;
    assert!(recovered.contains("\"ok\":true"), "{recovered}");
    let after: serde_json::Value = daemon
        .handle(formless_protocol::Request::GetTool { id: id.clone() })
        .await
        .unwrap();
    assert_eq!(after["versions"][0]["code"], code);
    assert_eq!(after["recent_calls"].as_array().unwrap().len(), 3);
    assert_eq!(after["metrics"]["total"], 3);
    assert_eq!(after["metrics"]["failure"], 2);
    assert_eq!(after["metrics"]["success"], 1);
    assert!(after["approval"].is_object());

    let audit: Vec<formless_protocol::AuditEntry> = serde_json::from_value(
        daemon
            .handle(formless_protocol::Request::ListAudit {
                filter: Some("tool.data.clear".into()),
                limit: Some(10),
                before: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(audit.iter().any(|entry| {
        entry.action == "tool.data.clear" && entry.detail.contains("poisoned_cursor_fixture")
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_data_protocol_masks_values_audits_mutations_and_keeps_bundles_separate() {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-tool-data-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-tool-data-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let sid = store.create_session(None).unwrap().id;
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths).unwrap());
    let created = daemon
        .call_tool_direct(
            &sid,
            "create_tool",
            serde_json::json!({
                "name": "shared_data_fixture",
                "description": "local data-management fixture",
                "input_schema": {"type": "object"},
                "output_schema": {},
                "implementation_js": "function run(input){ store.set('token', input.token, {ns:'team'}); return {ok:true}; }",
                "capabilities": ["store:team"]
            }),
        )
        .await;
    assert!(created.contains("\"created\""), "{created}");
    let id = store
        .get_tool_by_name("shared_data_fixture")
        .unwrap()
        .unwrap()
        .0
        .id;
    let fixture_token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    let result = daemon
        .call_tool_direct(
            &sid,
            "shared_data_fixture",
            serde_json::json!({"token": fixture_token}),
        )
        .await;
    assert!(result.contains("\"ok\":true"), "{result}");

    let namespaces: Vec<formless_protocol::ToolDataNamespaceInfo> = serde_json::from_value(
        daemon
            .handle(formless_protocol::Request::ListToolData { id: id.clone() })
            .await
            .unwrap(),
    )
    .unwrap();
    let shared = namespaces
        .iter()
        .find(|info| info.namespace == "store:team")
        .unwrap();
    assert!(shared.shared);
    assert!(shared.writers.iter().any(|writer| writer == "shared_data_fixture"));
    assert_eq!(shared.entries[0].key, "token");

    let masked: formless_protocol::ToolDataValue = serde_json::from_value(
        daemon
            .handle(formless_protocol::Request::ShowToolData {
                id: id.clone(),
                namespace: "store:team".into(),
                key: "token".into(),
                reveal: false,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(masked.masked);
    assert!(!masked.value.contains(fixture_token));
    let revealed: formless_protocol::ToolDataValue = serde_json::from_value(
        daemon
            .handle(formless_protocol::Request::ShowToolData {
                id: id.clone(),
                namespace: "store:team".into(),
                key: "token".into(),
                reveal: true,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(revealed.revealed);
    assert_eq!(serde_json::from_str::<String>(&revealed.value).unwrap(), fixture_token);

    let export: formless_protocol::ToolDataBundle = serde_json::from_value(
        daemon
            .handle(formless_protocol::Request::ExportToolData {
                id: id.clone(),
                namespace: "store:team".into(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(export.format, "formless.tool-data");
    assert_eq!(export.values["token"], fixture_token);
    let tool_bundle = daemon
        .handle(formless_protocol::Request::ExportTool { id: id.clone() })
        .await
        .unwrap();
    assert!(!tool_bundle.to_string().contains(fixture_token));

    let refused = daemon
        .handle(formless_protocol::Request::ClearToolData {
            id: id.clone(),
            namespace: "store:team".into(),
            acknowledge_shared: false,
        })
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("acknowledging writers"));
    let cleared = daemon
        .handle(formless_protocol::Request::ClearToolData {
            id: id.clone(),
            namespace: "store:team".into(),
            acknowledge_shared: true,
        })
        .await
        .unwrap();
    assert_eq!(cleared["removed"], 1);
    let imported = daemon
        .handle(formless_protocol::Request::ImportToolData {
            id: id.clone(),
            namespace: "store:team".into(),
            bundle: export,
        })
        .await
        .unwrap();
    assert_eq!(imported["imported"], 1);
    assert_eq!(
        store.kv_get("shared:team", "token").unwrap(),
        Some(serde_json::json!(fixture_token))
    );
    let removed = daemon
        .handle(formless_protocol::Request::RemoveToolData {
            id: id.clone(),
            namespace: "store:team".into(),
            key: "token".into(),
        })
        .await
        .unwrap();
    assert_eq!(removed["removed"], true);

    let audit: Vec<formless_protocol::AuditEntry> = serde_json::from_value(
        daemon
            .handle(formless_protocol::Request::ListAudit {
                filter: Some("tool.data.".into()),
                limit: Some(20),
                before: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    for action in [
        "tool.data.reveal",
        "tool.data.export",
        "tool.data.clear",
        "tool.data.import",
        "tool.data.delete",
    ] {
        assert!(audit.iter().any(|entry| entry.action == action), "missing {action}");
    }
}
