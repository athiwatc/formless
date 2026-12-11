//! In-process daemon with a temporary registry. The fixture never runs source,
//! starts a provider, or connects to a network.
#[path = "support/env.rs"]
mod credential_env;

use anyhow::Result;
use formless_core::{daemon::Daemon, Config, Paths, Store};
use formless_protocol::{ModuleDetail, ModuleInfo, RegistryVersions, Request, ToolDetail};
use formless_runtime::Capabilities;
use serde_json::{json, Value};
use std::sync::Arc;

fn source(v: i64) -> String {
    if v == 200 {
        "function run() { return 'current'; }".to_owned()
    } else {
        format!(
            "/* stored v{v} ไทย {} */\nfunction run() {{ return {v}; }}",
            "昔".repeat(1024)
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_detail_is_bounded_exact_and_compatible_with_old_clients() {
    let _env = credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-registry-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let mut config = Config::default();
    config.naming.enabled = false;
    config.save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let mut id = String::new();
    for v in 1..=200 {
        let code = source(v);
        let (tool, version) = store
            .create_tool_version(
                "fixture_report",
                "fixture",
                "{}",
                "{}",
                &code,
                &Capabilities::default(),
                64,
                "user",
            )
            .unwrap();
        assert_eq!(version, v);
        id = tool.id;
        store
            .create_module_version("fixture_utils", "fixture", &code, "agent")
            .unwrap();
    }
    for status in ["success", "failure", "denied", "cancelled"] {
        store
            .record_invocation(
                &id,
                7,
                None,
                None,
                None,
                status,
                "",
                "example-input",
                "{}",
                "",
                12,
                100,
            )
            .unwrap();
    }
    drop(store);
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let tool = |versions| Request::GetTool {
        id: id.clone(),
        versions,
    };
    let module = |versions| Request::GetModule {
        id: "FIXTURE_utils".into(),
        versions,
    };
    let current = daemon.handle(Request::get_tool(id.clone())).await.unwrap();
    let current_module = daemon
        .handle(Request::get_module("fixture_utils".into()))
        .await
        .unwrap();
    let check_one = |value: &Value, version| {
        assert_eq!(value["versions"].as_array().unwrap().len(), 1);
        assert_eq!(value["versions"][0]["version"], version);
        assert_eq!(value["versions"][0]["code"], source(version));
    };
    for value in [&current, &current_module] {
        check_one(value, 200);
        assert!(value.get("version_summaries").is_none());
        assert!(
            value.to_string().len() < 16_384,
            "default should not grow with history"
        );
    }
    let metrics = current["version_metrics"].as_array().unwrap();
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0][0], 200);
    assert!(current["schema_compatibility"].is_object());

    let history = daemon
        .handle(tool(RegistryVersions::History))
        .await
        .unwrap();
    check_one(&history, 200);
    let d: ToolDetail = serde_json::from_value(history).unwrap();
    assert_eq!(d.version_metrics.len(), 1);
    assert_eq!(d.history().len(), 200);
    let seventh = &d.version_summaries[6];
    assert_eq!(seventh.calls, Some(4));
    assert_eq!(seventh.success_rate, Some(0.5));
    assert_eq!(d.version_summaries[199].calls, Some(0));
    assert_eq!(d.version_summaries[199].success_rate, None);
    let module_history = daemon
        .handle(module(RegistryVersions::History))
        .await
        .unwrap();
    check_one(&module_history, 200);
    let m: ModuleDetail = serde_json::from_value(module_history).unwrap();
    assert_eq!(m.history().len(), 200);
    assert_eq!(m.version_summaries[6].calls, None);

    for (req, author) in [
        (tool(RegistryVersions::Summaries), "user"),
        (module(RegistryVersions::Summaries), "agent"),
    ] {
        let value = daemon.handle(req).await.unwrap();
        assert_eq!(value["versions"], json!([]));
        if let Some(metrics) = value.get("version_metrics") {
            assert_eq!(metrics, &json!([]));
        }
        let rows = value["version_summaries"].as_array().unwrap();
        assert_eq!(rows.len(), 200);
        for (index, row) in rows.iter().enumerate() {
            let v = index as i64 + 1;
            assert_eq!(row["version"], v);
            assert_eq!(row["author"], author);
            assert!(row["created_at"].is_string());
            assert_eq!(row["size_bytes"], source(v).len());
            assert!(row.get("code").is_none());
        }
        assert!(!value.to_string().contains("stored v"));
    }

    let exact = daemon
        .handle(tool(RegistryVersions::Version(7)))
        .await
        .unwrap();
    check_one(&exact, 7);
    assert_eq!(exact["version_metrics"].as_array().unwrap().len(), 1);
    assert_eq!(exact["version_metrics"][0][0], 7);
    assert_eq!(exact["version_metrics"][0][1]["total"], 4);
    assert_eq!(exact["version_metrics"][0][1]["success_rate"], 0.5);
    assert!(!exact.to_string().contains("example-input"));
    check_one(
        &daemon
            .handle(module(RegistryVersions::Version(7)))
            .await
            .unwrap(),
        7,
    );
    for v in [-1, 0, 201] {
        for req in [
            tool(RegistryVersions::Version(v)),
            module(RegistryVersions::Version(v)),
        ] {
            assert!(
                daemon.handle(req).await.is_err(),
                "no latest fallback for v{v}"
            );
        }
    }

    // Existing binaries omit the selector. Their wire contract is identical
    // to explicit full exports, including ascending order and per-version metrics.
    for (legacy, all) in [
        (
            json!({"type":"get_tool","id":id}),
            tool(RegistryVersions::All),
        ),
        (
            json!({"type":"get_module","id":"fixture_utils"}),
            module(RegistryVersions::All),
        ),
    ] {
        let old = daemon
            .handle(serde_json::from_value(legacy).unwrap())
            .await
            .unwrap();
        let full = daemon.handle(all).await.unwrap();
        assert!(old == full);
        assert_eq!(full["versions"].as_array().unwrap().len(), 200);
        assert_eq!(full["versions"][0]["code"], source(1));
        assert!(full.get("version_summaries").is_none());
        if let Some(metrics) = full.get("version_metrics") {
            assert_eq!(metrics.as_array().unwrap().len(), 200);
        }
        assert!(full.to_string().len() > 600_000);
        eprintln!(
            "200 versions: default Tool {} B, module {} B; {} full {} B",
            current.to_string().len(),
            current_module.to_string().len(),
            if full.get("tool").is_some() {
                "Tool"
            } else {
                "module"
            },
            full.to_string().len()
        );
    }

    // A disjoint historical body that SQLite cannot decode as text proves
    // projection happens before row conversion, not merely before serialization.
    let conn = rusqlite::Connection::open(paths.db_file()).unwrap();
    for table in ["tool_versions", "module_versions"] {
        conn.execute(
            &format!("UPDATE {table} SET code=x'FF' WHERE version=1"),
            [],
        )
        .unwrap();
    }
    drop(conn);
    for selection in [
        RegistryVersions::Current,
        RegistryVersions::History,
        RegistryVersions::Summaries,
        RegistryVersions::Version(7),
    ] {
        daemon.handle(tool(selection)).await.unwrap();
        daemon.handle(module(selection)).await.unwrap();
    }
    for selection in [RegistryVersions::All, RegistryVersions::Version(1)] {
        assert!(daemon.handle(tool(selection)).await.is_err());
        assert!(daemon.handle(module(selection)).await.is_err());
    }
    let diff = daemon
        .handle(Request::DiffToolVersions {
            id,
            from: 7,
            to: 200,
        })
        .await
        .unwrap();
    assert!(diff["diff"].as_str().unwrap().contains("stored v7"));
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

// Hold the current body constant: adding 199 versions may only change
// numeric labels on the default path, not the source payload shape.
#[test]
fn registry_projection_size_tracks_current_source_not_retained_history() -> Result<()> {
    let store = Store::open_in_memory()?;
    let current = "function run(){return 1}".to_owned();
    let save = |code: &str| -> Result<_> {
        let (tool, version) = store.create_tool_version(
            "read_panel",
            "panel",
            "{}",
            "{}",
            code,
            &Capabilities::default(),
            64,
            "user",
        )?;
        let (module, saved) =
            store.create_module_version("panel_utils", "helpers", code, "agent")?;
        assert_eq!(version, saved);
        Ok((tool.id, module))
    };
    let (id, first) = save(&current)?;
    let size = |version, module: &ModuleInfo| -> Result<_> {
        let tool = store
            .tool_detail_for(&id, RegistryVersions::default())?
            .unwrap();
        let detail = store
            .module_detail_for(&module.id, RegistryVersions::default())?
            .unwrap();
        let bodies = &detail.versions;
        assert_eq!(tool.versions.len(), 1);
        assert_eq!(tool.version_metrics.len(), 1);
        assert_eq!(tool.versions[0].version, version);
        assert_eq!(tool.versions[0].code, current);
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0].version, version);
        assert_eq!(bodies[0].code, current);
        Ok((
            serde_json::to_vec(&tool)?.len(),
            serde_json::to_vec(&detail)?.len(),
        ))
    };
    let before = size(1, &first)?;
    let historical = |v| format!("/*{}*/function run(){{return {v}}}", "昔".repeat(1024));
    for v in 2..200 {
        save(&historical(v))?;
    }
    let (_, last) = save(&current)?;
    let after = size(200, &last)?;
    assert!(after.0.abs_diff(before.0) <= 64 && after.1.abs_diff(before.1) <= 64);
    let full = serde_json::to_vec(&store.tool_detail(&id)?.unwrap())?.len();
    assert!(full > after.0 + 600_000);
    eprintln!("Registry bytes: 1 vs 200 versions: {before:?} vs {after:?}; full Tool {full}");

    for status in ["success", "failure", "denied", "cancelled"] {
        store.record_invocation(
            &id,
            7,
            None,
            None,
            None,
            status,
            "",
            "not-requested",
            "{}",
            "",
            12,
            100,
        )?;
    }
    let history = store
        .tool_detail_for(&id, RegistryVersions::Summaries)?
        .unwrap();
    assert!(history.versions.is_empty() && history.version_metrics.is_empty());
    assert_eq!(history.version_summaries.len(), 200);
    let seventh = &history.version_summaries[6];
    assert_eq!((seventh.calls, seventh.success_rate), (Some(4), Some(0.5)));
    assert_eq!(seventh.size_bytes, historical(7).len() as u64);
    let module_rows = store
        .module_detail_for(&last.id, RegistryVersions::Summaries)?
        .unwrap()
        .version_summaries;
    assert_eq!(module_rows[6].size_bytes, seventh.size_bytes);
    let selected = RegistryVersions::Version(7);
    let tool = store.tool_detail_for(&id, selected)?.unwrap();
    assert!(tool.recent_calls.is_empty() && tool.example.is_none());
    assert_eq!(tool.versions.len(), 1);
    assert_eq!(tool.versions[0].code, historical(7));
    assert_eq!(tool.version_metrics[0].1.success_rate, Some(0.5));
    let bodies = store
        .module_detail_for(&last.id, selected)?
        .unwrap()
        .versions;
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0].code, historical(7));
    let missing = RegistryVersions::Version(201);
    assert!(store
        .tool_detail_for(&id, missing)?
        .unwrap()
        .versions
        .is_empty());
    assert!(store
        .module_detail_for(&last.id, missing)?
        .unwrap()
        .versions
        .is_empty());
    Ok(())
}
