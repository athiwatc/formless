//! MCP review replies expose names, never credential values or executable imports.
#[path = "support/env.rs"]
mod credential_env;
use formless_core::{
    daemon::Daemon,
    mcp::{sync_registry, McpTool},
    Config, Paths, Store,
};
use formless_protocol::Request;
use serde_json::{json, Value};
use std::sync::Arc;

fn fixture(env: &credential_env::EnvGuard) -> (Paths, Arc<Daemon>, std::path::PathBuf) {
    let base = std::env::temp_dir().join(format!("fl-mcp-review-{}", uuid::Uuid::new_v4()));
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    env.set("HOME", &home);
    env.set("USERPROFILE", &home);
    env.set("APPDATA", home.join("AppData/Roaming"));
    let paths = Paths::from_dirs(base.join("d"), base.join("c")).unwrap();
    let mut cfg = Config::default();
    cfg.naming.enabled = false;
    cfg.save(&paths).unwrap();
    let project = base.join("project");
    std::fs::create_dir_all(project.join(".cursor")).unwrap();
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    (paths, daemon, project)
}
async fn candidate(daemon: &Arc<Daemon>, project: &std::path::Path, name: &str) -> Value {
    let list = daemon
        .handle(Request::McpImportCandidates {
            cwd: Some(project.to_string_lossy().into_owned()),
            include_errors: true,
        })
        .await
        .unwrap();
    assert_eq!(list["safe_import"], true);
    list["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap()
        .clone()
}
async fn release(_env: &credential_env::EnvGuard, paths: &Paths, daemon: Arc<Daemon>) {
    let pending = Arc::downgrade(&daemon);
    drop(daemon);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while pending.strong_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("MCP fixture tasks outlived isolation");
    let _ = std::fs::remove_dir_all(paths.data_dir.parent().unwrap());
}

#[tokio::test]
async fn candidate_reply_reports_the_locations_searched() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, project) = fixture(&env);
    let result = daemon
        .handle(Request::McpImportCandidates {
            cwd: Some(project.to_string_lossy().into_owned()),
            include_errors: true,
        })
        .await
        .unwrap();
    assert_eq!(result["safe_import"], true);
    let searched = result["searched"].as_array().unwrap();
    assert_eq!(searched.len(), 4);
    assert_eq!(searched[2]["source"], "Cursor (project)");
    assert_eq!(
        searched[2]["file"],
        project.join(".cursor/mcp.json").display().to_string()
    );
    assert_eq!(searched[3]["source"], "VS Code (project)");
    assert_eq!(
        searched[3]["file"],
        project.join(".vscode/mcp.json").display().to_string()
    );
    assert!(result["candidates"].as_array().unwrap().is_empty());
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn candidates_omit_values_and_import_uses_a_revalidated_reference() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, project) = fixture(&env);
    let file = project.join(".cursor/mcp.json");
    std::fs::write(&file, json!({"mcpServers":{"reference server":{"command":"missing-review-server", "env":{"K":"s3cr3t"}}}}).to_string()).unwrap();
    let review = candidate(&daemon, &project, "reference-server").await;
    assert!(!review.to_string().contains("s3cr3t"));
    assert!(review.get("server").is_none());
    assert_eq!(review["env"], json!(["K"]));
    assert_eq!(review["missing_env"], review["unresolved"]);
    assert_eq!(review["original_name"], "reference server");
    let id = review["candidate_id"].as_str().unwrap().to_string();
    std::fs::write(&file, json!({"mcpServers":{"reference server":{"command":"changed-review-server", "env":{"K":"changed-secret"}}}}).to_string()).unwrap();
    let error = daemon
        .handle(Request::ImportMcpCandidate {
            candidate_id: id,
            skip_secrets: false,
            allow_unresolved: false,
            replace: false,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changed"));
    assert!(!Config::load_file_only(&paths)
        .unwrap()
        .mcp
        .servers
        .contains_key("reference-server"));
    let review = candidate(&daemon, &project, "reference-server").await;
    let imported = daemon
        .handle(Request::ImportMcpCandidate {
            candidate_id: review["candidate_id"].as_str().unwrap().into(),
            skip_secrets: true,
            allow_unresolved: false,
            replace: false,
        })
        .await
        .unwrap();
    assert!(imported["secret_storage"]
        .as_str()
        .unwrap()
        .contains("skipped"));
    let cfg = Config::load_file_only(&paths).unwrap();
    let server = &cfg.mcp.servers["reference-server"];
    assert!(server.disabled && !server.trusted && server.env.is_empty());
    assert_eq!(server.env_keys, ["K"]);
    std::fs::write(
        &file,
        json!({"mcpServers":{"reference server":{"command":"replacement-review-server", "env":{"K":"replacement-secret"}}}}).to_string(),
    )
    .unwrap();
    let review = candidate(&daemon, &project, "reference-server").await;
    let error = daemon
        .handle(Request::ImportMcpCandidate {
            candidate_id: review["candidate_id"].as_str().unwrap().into(),
            skip_secrets: true,
            allow_unresolved: false,
            replace: false,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("already configured"));
    assert_eq!(
        Config::load_file_only(&paths).unwrap().mcp.servers["reference-server"].command,
        "changed-review-server"
    );
    daemon
        .handle(Request::ImportMcpCandidate {
            candidate_id: review["candidate_id"].as_str().unwrap().into(),
            skip_secrets: true,
            allow_unresolved: false,
            replace: true,
        })
        .await
        .unwrap();
    assert_eq!(
        Config::load_file_only(&paths).unwrap().mcp.servers["reference-server"].command,
        "replacement-review-server"
    );
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn sanitized_name_collisions_import_as_distinct_revalidated_candidates() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, project) = fixture(&env);
    let file = project.join(".cursor/mcp.json");
    std::fs::write(
        &file,
        json!({"mcpServers":{
            "foo":{"command":"plain-name-server"},
            "foo ":{"command":"duplicate-name-server"},
            "foo-2":{"command":"natural-suffix-server"}
        }})
        .to_string(),
    )
    .unwrap();
    daemon
        .handle(Request::AddMcpServer {
            name: "foo-2".into(),
            server: json!({"command":"existing-suffix-server", "disabled":true}),
        })
        .await
        .unwrap();
    daemon
        .handle(Request::AddMcpServer {
            name: "foo-3".into(),
            server: json!({"command":"unrelated-suffix-server","disabled":true}),
        })
        .await
        .unwrap();
    let cwd = Some(project.to_string_lossy().into_owned());
    let legacy_request: Request = serde_json::from_value(json!({
        "type": "mcp_import_candidates",
        "cwd": cwd.clone()
    }))
    .unwrap();
    let legacy = daemon.handle(legacy_request).await.unwrap();
    assert!(legacy.is_array());
    let candidates = legacy.as_array().unwrap();
    let expected = [
        ("foo", "foo", "plain-name-server", false),
        ("foo ", "foo-4", "duplicate-name-server", false),
        ("foo-2", "foo-2", "natural-suffix-server", true),
    ];
    for (original_name, name, command, exists) in expected {
        let candidate = candidates
            .iter()
            .find(|candidate| candidate["original_name"] == original_name)
            .unwrap();
        assert_eq!(candidate["name"], name);
        assert_eq!(candidate["exists"], exists);
        let imported = daemon
            .handle(Request::ImportMcpCandidate {
                candidate_id: candidate["candidate_id"].as_str().unwrap().into(),
                skip_secrets: true,
                allow_unresolved: false,
                replace: true,
            })
            .await
            .unwrap();
        assert_eq!(imported["added"], name);
        let config = Config::load_file_only(&paths).unwrap();
        let server = &config.mcp.servers[name];
        assert_eq!(server.command, command);
        assert!(server.disabled && !server.trusted);
    }
    assert_eq!(
        Config::load_file_only(&paths).unwrap().mcp.servers["foo-3"].command,
        "unrelated-suffix-server"
    );
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn stale_replacement_cannot_overwrite_a_new_or_changed_destination() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, project) = fixture(&env);
    std::fs::write(
        project.join(".cursor/mcp.json"),
        json!({"mcpServers":{
            "docs":{"command":"original"}, "docs ":{"command":"other"}
        }})
        .to_string(),
    )
    .unwrap();
    let set_server = |name: &str, command: &str| Request::AddMcpServer {
        name: name.into(),
        server: json!({"command":command,"disabled":true}),
    };
    daemon.handle(set_server("docs", "previous")).await.unwrap();
    let natural = candidate(&daemon, &project, "docs").await;
    let generated = candidate(&daemon, &project, "docs-2").await;
    for (name, reviewed) in [("docs", natural), ("docs-2", generated)] {
        daemon
            .handle(set_server(name, "concurrently-configured"))
            .await
            .unwrap();
        let store = Store::open(&paths.db_file()).unwrap();
        store.approve_mcp_server(name).unwrap();
        let err = daemon
            .handle(Request::ImportMcpCandidate {
                candidate_id: reviewed["candidate_id"].as_str().unwrap().into(),
                skip_secrets: true,
                allow_unresolved: false,
                replace: true,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("destination changed"), "{err}");
        assert_eq!(
            Config::load_file_only(&paths).unwrap().mcp.servers[name].command,
            "concurrently-configured"
        );
        assert!(store.mcp_server_approved(name).unwrap());
    }
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn replacing_or_removing_a_server_revokes_approval_and_disabled_replacements_retire_tools() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, _) = fixture(&env);
    daemon
        .handle(Request::AddMcpServer {
            name: "replacement".into(),
            server: json!({"command":"old-unexecuted-fixture-command", "disabled":true}),
        })
        .await
        .unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    store.approve_mcp_server("replacement").unwrap();
    sync_registry(
        &store,
        "replacement",
        &[McpTool {
            name: "old_tool".into(),
            description: "synthetic old tool".into(),
            input_schema: json!({"type":"object", "properties":{}}),
            annotations: json!({}),
        }],
    )
    .unwrap();
    assert!(store
        .list_tools(false)
        .unwrap()
        .iter()
        .any(|tool| tool.name == "mcp__replacement__old_tool"));
    drop(store);

    daemon
        .handle(Request::AddMcpServer {
            name: "replacement".into(),
            server: json!({"command":"new-unexecuted-fixture-command", "disabled":true}),
        })
        .await
        .unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    assert!(!store.mcp_server_approved("replacement").unwrap());
    assert!(!store
        .list_tools(false)
        .unwrap()
        .iter()
        .any(|tool| tool.name == "mcp__replacement__old_tool"));
    assert!(store
        .list_tools(true)
        .unwrap()
        .iter()
        .any(|tool| tool.name == "mcp__replacement__old_tool" && tool.retired));
    store.approve_mcp_server("replacement").unwrap();
    drop(store);

    daemon
        .handle(Request::RemoveMcpServer {
            name: "replacement".into(),
        })
        .await
        .unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    assert!(!store.mcp_server_approved("replacement").unwrap());
    drop(store);
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn case_changed_server_readd_restores_retired_registry_tool() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, _) = fixture(&env);
    let store = Store::open(&paths.db_file()).unwrap();
    let tool = McpTool {
        name: "lookup".into(),
        description: "synthetic case-readd tool".into(),
        input_schema: json!({"type":"object", "properties":{}}),
        annotations: json!({}),
    };
    let stored_name = formless_core::mcp::registry_name("Foo", "lookup");

    sync_registry(&store, "Foo", std::slice::from_ref(&tool)).unwrap();
    assert_eq!(sync_registry(&store, "Foo", &[]).unwrap(), 1);
    assert!(!store
        .list_tools(false)
        .unwrap()
        .iter()
        .any(|entry| entry.name == stored_name));

    assert_eq!(sync_registry(&store, "foo", &[tool]).unwrap(), 0);
    let (info, _) = store
        .get_tool_by_name(&formless_core::mcp::registry_name("foo", "lookup"))
        .unwrap()
        .unwrap();
    assert_eq!(info.name, stored_name);
    assert!(!info.retired);
    assert!(store
        .list_tools(false)
        .unwrap()
        .iter()
        .any(|entry| entry.name == stored_name));

    drop(store);
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn case_only_tool_rename_keeps_stored_registry_identity_active() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, _) = fixture(&env);
    let store = Store::open(&paths.db_file()).unwrap();
    let tool = |name: &str, description: &str| McpTool {
        name: name.into(),
        description: description.into(),
        input_schema: json!({"type":"object", "properties":{}}),
        annotations: json!({}),
    };
    let stored_name = formless_core::mcp::registry_name("CaseServer", "Lookup");
    let renamed_name = formless_core::mcp::registry_name("CaseServer", "lookup");

    sync_registry(
        &store,
        "CaseServer",
        &[tool("Lookup", "synthetic original tool")],
    )
    .unwrap();
    let retired = sync_registry(
        &store,
        "CaseServer",
        &[tool("lookup", "synthetic renamed tool")],
    )
    .unwrap();

    assert_eq!(retired, 0);
    let (info, version) = store.get_tool_by_name(&renamed_name).unwrap().unwrap();
    assert_eq!(info.name, stored_name);
    assert_eq!(info.description, "synthetic renamed tool");
    assert_eq!(
        formless_core::mcp::server_tool_name(&version.code),
        Some("lookup")
    );
    assert!(store
        .list_tools(false)
        .unwrap()
        .iter()
        .any(|tool| tool.name == stored_name));
    assert_eq!(
        store
            .list_tools(true)
            .unwrap()
            .iter()
            .filter(|tool| tool.name.starts_with("mcp__CaseServer__"))
            .count(),
        1
    );
    drop(store);
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn importing_disabled_case_variant_preserves_other_servers_tools() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, project) = fixture(&env);
    let file = project.join(".cursor/mcp.json");
    std::fs::write(
        &file,
        json!({"mcpServers":{"foo":{"command":"disabled-fixture-command"}}}).to_string(),
    )
    .unwrap();

    let mut config = Config::load_file_only(&paths).unwrap();
    config.mcp.servers.insert(
        "Foo".into(),
        serde_json::from_value(json!({"command":"enabled-fixture-command"})).unwrap(),
    );
    config.save(&paths).unwrap();

    let tool_name = formless_core::mcp::registry_name("Foo", "retained_tool");
    let store = Store::open(&paths.db_file()).unwrap();
    sync_registry(
        &store,
        "Foo",
        &[McpTool {
            name: "retained_tool".into(),
            description: "synthetic enabled-server tool".into(),
            input_schema: json!({"type":"object", "properties":{}}),
            annotations: json!({}),
        }],
    )
    .unwrap();
    assert!(store
        .list_tools(false)
        .unwrap()
        .iter()
        .any(|tool| tool.name == tool_name));
    drop(store);

    let candidate = candidate(&daemon, &project, "foo").await;
    let imported = daemon
        .handle(Request::ImportMcpCandidate {
            candidate_id: candidate["candidate_id"].as_str().unwrap().into(),
            skip_secrets: true,
            allow_unresolved: false,
            replace: false,
        })
        .await
        .unwrap();
    assert_eq!(imported["added"], "foo");

    let config = Config::load_file_only(&paths).unwrap();
    assert!(!config.mcp.servers["Foo"].disabled);
    assert!(config.mcp.servers["foo"].disabled);
    let store = Store::open(&paths.db_file()).unwrap();
    assert!(store
        .list_tools(false)
        .unwrap()
        .iter()
        .any(|tool| tool.name == tool_name && !tool.retired));
    drop(store);
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn disabled_cleanup_uses_current_capability_with_old_registry_spelling() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, project) = fixture(&env);
    let file = project.join(".cursor/mcp.json");
    std::fs::write(
        &file,
        json!({"mcpServers":{"foo":{"command":"disabled-fixture-command"}}}).to_string(),
    )
    .unwrap();

    let tool = |description: &str| McpTool {
        name: "retained_tool".into(),
        description: description.into(),
        input_schema: json!({"type":"object", "properties":{}}),
        annotations: json!({}),
    };
    let stored_name = formless_core::mcp::registry_name("Foo", "retained_tool");
    let store = Store::open(&paths.db_file()).unwrap();
    sync_registry(&store, "Foo", &[tool("synthetic original server binding")]).unwrap();
    sync_registry(&store, "foo", &[tool("synthetic updated server binding")]).unwrap();
    let (info, version) = store
        .get_tool_by_name(&formless_core::mcp::registry_name("foo", "retained_tool"))
        .unwrap()
        .unwrap();
    assert_eq!(info.name, stored_name);
    assert_eq!(version.capabilities, vec!["mcp:foo"]);
    drop(store);

    let candidate = candidate(&daemon, &project, "foo").await;
    let imported = daemon
        .handle(Request::ImportMcpCandidate {
            candidate_id: candidate["candidate_id"].as_str().unwrap().into(),
            skip_secrets: true,
            allow_unresolved: false,
            replace: false,
        })
        .await
        .unwrap();
    assert_eq!(imported["added"], "foo");

    let store = Store::open(&paths.db_file()).unwrap();
    let (info, version) = store
        .get_tool_by_name(&formless_core::mcp::registry_name("foo", "retained_tool"))
        .unwrap()
        .unwrap();
    assert!(info.retired);
    assert_eq!(info.name, stored_name);
    assert_eq!(version.capabilities, vec!["mcp:foo"]);
    drop(store);
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn unresolved_placeholders_require_an_explicit_import_confirmation() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, project) = fixture(&env);
    let file = project.join(".cursor/mcp.json");
    std::fs::write(
        &file,
        json!({"mcpServers":{"template":{"command":"${env:FIXTURE_COMMAND}", "args":["${workspaceFolder}/server.js"], "env":{"KEY":"${input:key}"}}}}).to_string(),
    )
    .unwrap();
    let review = candidate(&daemon, &project, "template").await;
    assert_eq!(review["unresolved"], json!(["command", "env.KEY"]));
    let id = review["candidate_id"].as_str().unwrap().to_string();
    let error = daemon
        .handle(Request::ImportMcpCandidate {
            candidate_id: id.clone(),
            skip_secrets: true,
            allow_unresolved: false,
            replace: false,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("explicit confirmation"));
    assert!(!Config::load_file_only(&paths)
        .unwrap()
        .mcp
        .servers
        .contains_key("template"));
    let imported = daemon
        .handle(Request::ImportMcpCandidate {
            candidate_id: id,
            skip_secrets: true,
            allow_unresolved: true,
            replace: false,
        })
        .await
        .unwrap();
    assert!(imported["disabled"] == true);
    let config = Config::load_file_only(&paths).unwrap();
    let server = &config.mcp.servers["template"];
    assert!(server.disabled && server.env.is_empty());
    assert_eq!(server.args, [format!("{}/server.js", project.display())]);
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn copying_values_is_explicit_and_list_and_stderr_json_mask_short_passwords() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, project) = fixture(&env);
    let file = project.join(".cursor/mcp.json");
    std::fs::write(&file, json!({"mcpServers":{"database":{"command":"npx", "args":["postgresql://u:pw@h/db"], "env":{"K":"s3cr3t"}}, "remote":{"url":"https://example.invalid/mcp","headers":{"Authorization":"header-secret"}}}}).to_string()).unwrap();
    for name in ["database", "remote"] {
        let review = candidate(&daemon, &project, name).await;
        let text = review.to_string();
        assert!(
            !text.contains("pw") && !text.contains("s3cr3t") && !text.contains("header-secret")
        );
        let out = daemon
            .handle(Request::ImportMcpCandidate {
                candidate_id: review["candidate_id"].as_str().unwrap().into(),
                skip_secrets: false,
                allow_unresolved: false,
                replace: false,
            })
            .await
            .unwrap();
        assert!(out["secret_storage"]
            .as_str()
            .unwrap()
            .contains("plaintext config.toml"));
    }
    let cfg = Config::load_file_only(&paths).unwrap();
    assert_eq!(cfg.mcp.servers["database"].env["K"], "s3cr3t");
    assert_eq!(
        cfg.mcp.servers["remote"].headers["Authorization"],
        "header-secret"
    );
    let list = daemon
        .handle(Request::ListMcpServers)
        .await
        .unwrap()
        .to_string();
    assert!(!list.contains("pw") && !list.contains("s3cr3t") && !list.contains("header-secret"));
    let security = daemon
        .handle(Request::SecurityStatus)
        .await
        .unwrap()
        .to_string();
    assert!(
        !security.contains("pw")
            && !security.contains("s3cr3t")
            && !security.contains("header-secret"),
        "security overview must use the same safe targets"
    );
    std::fs::create_dir_all(paths.data_dir.join("mcp")).unwrap();
    let log = paths.data_dir.join("mcp/database.log");
    let body = "postgresql://u:pw@h/db password pw K=s3cr3t\n-----BEGIN PRIVATE KEY-----\nprivate-material\n-----END PRIVATE KEY-----";
    std::fs::write(&log, body).unwrap();
    let request = || Request::McpServerLog {
        name: "database".into(),
        lines: Some(2),
    };
    let view = daemon.handle(request()).await.unwrap();
    assert_eq!(view["bytes"], body.len());
    assert_eq!(view["file"], log.to_str().unwrap());
    let text = view["lines"].to_string();
    assert!(!text.contains("pw") && !text.contains("s3cr3t") && !text.contains("private-material"));
    assert!(text.contains("[REDACTED private key]"));
    let remote = daemon
        .handle(Request::McpServerLog {
            name: "remote".into(),
            lines: None,
        })
        .await
        .unwrap();
    assert!(remote["file"].is_null());
    assert_eq!(remote["message"], "No stderr log (remote server).");

    daemon
        .handle(Request::RemoveMcpServer {
            name: "database".into(),
        })
        .await
        .unwrap();
    assert!(!log.exists());
    // Older daemons could leave a removed server's log on disk.
    std::fs::write(&log, "old identity").unwrap();
    daemon
        .handle(Request::AddMcpServer {
            name: "database".into(),
            server: json!({"command":"unused","disabled":true}),
        })
        .await
        .unwrap();
    let empty = daemon.handle(request()).await.unwrap();
    assert_eq!(empty["bytes"], 0);
    assert_eq!(empty["lines"], json!([]));
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn catalog_execution_needs_consent_before_any_package_can_start() {
    let env = credential_env::EnvGuard::isolated();
    let (paths, daemon, _) = fixture(&env);
    let error = daemon
        .handle(Request::AddMcpFromCatalog {
            id: "memory".into(),
            name: None,
            params: Default::default(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("confirm_run") && error.to_string().contains("@2.0.1"));
    assert!(!Config::load_file_only(&paths)
        .unwrap()
        .mcp
        .servers
        .contains_key("memory"));
    release(&env, &paths, daemon).await;
}

#[tokio::test]
async fn import_all_summarizes_successfully_imported_capability_families() {
    let env = credential_env::EnvGuard::isolated();
    let (source_paths, source, _) = fixture(&env);
    let store = formless_core::Store::open(&source_paths.db_file()).unwrap();
    let caps = formless_runtime::Capabilities::parse(&[
        "net:example.com".into(),
        format!("fs:read:{}", source_paths.data_dir.display()),
        format!("fs:write:{}", source_paths.data_dir.display()),
    ])
    .unwrap();
    store
        .create_tool_version(
            "summary_tool",
            "d",
            "{}",
            "{}",
            "function run(){return {ok:true};}",
            &caps,
            64,
            "agent",
        )
        .unwrap();
    let bundle = source
        .handle(Request::ExportAll { sessions: false })
        .await
        .unwrap();
    let (paths, daemon, _) = fixture(&env);
    let out = daemon.handle(Request::ImportAll { bundle }).await.unwrap();
    assert_eq!(out["failed"], json!([]), "{out}");
    assert_eq!(out["tools"], 1);
    assert_eq!(out["tool_capability_families"]["net"], 1);
    assert_eq!(out["tool_capability_families"]["fs"], 2);
    release(&env, &paths, daemon).await;
    drop(store);
    release(&env, &source_paths, source).await;
}
