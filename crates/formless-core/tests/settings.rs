//! SetSetting (SPEC §13): validated, allow-listed, written by the daemon.

use formless_core::{Config, Paths};
use formless_protocol::Request;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread")]
async fn saving_an_unmatched_routing_subset_returns_actionable_warnings() {
    use serde_json::json;
    let root = std::env::temp_dir().join(format!("fl-routing-settings-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
    let mut config = Config::default();
    config.provider.routing_models = vec!["primary".into(), "budget".into()];
    config.save(&paths).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let saved = daemon
        .handle(Request::SetSetting {
            key: "provider.routing_strong_models".into(),
            value: json!(["typo"]),
        })
        .await
        .unwrap();
    let warnings = saved["routing_warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0].as_str().unwrap().contains("typo"));
    assert!(warnings[1].as_str().unwrap().contains("primary"));
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn map_updates_preserve_siblings_remove_entries_and_validate_atomically() {
    use serde_json::json;
    let mut cfg = Config::default();
    for (key, first, second) in [
        (
            "provider.prices",
            json!({"input":1,"output":2}),
            json!({"input":3,"output":4}),
        ),
        ("provider.model_context_tokens", json!(1000), json!(2000)),
        ("provider.model_audio_input", json!(true), json!(false)),
        ("provider.model_pdf_input", json!(false), json!(true)),
        ("tui.colors", json!("red"), json!("blue")),
    ] {
        cfg.set_key(key, json!({"old": first})).unwrap();
        let expected_first = cfg.setting_value(&format!("{key}.old")).unwrap().unwrap();
        let mut replacement = cfg.clone();
        replacement.set_key(key, json!({"new":second})).unwrap();
        let expected_second = replacement
            .setting_value(&format!("{key}.new"))
            .unwrap()
            .unwrap();
        cfg.merge_key(key, json!({"vendor/model.4.5": second}))
            .unwrap();
        assert_eq!(
            cfg.setting_value(key)
                .unwrap()
                .unwrap()
                .as_object()
                .unwrap()
                .len(),
            2
        );
        let entry = format!("{key}.vendor/model.4.5");
        assert_eq!(cfg.setting_value(&entry).unwrap(), Some(expected_second));
        cfg.set_key(&entry, serde_json::Value::Null).unwrap();
        assert_eq!(
            cfg.setting_value(key).unwrap(),
            Some(json!({"old":expected_first}))
        );
        cfg.merge_key(key, json!({"old":null})).unwrap();
        assert_eq!(cfg.setting_value(key).unwrap(), Some(json!({})));
        cfg.merge_key(key, json!({"a":first,"b":second})).unwrap();
        let before = serde_json::to_value(&cfg).unwrap();
        assert!(cfg.merge_key(key, json!({"a": null,"bad":[true]})).is_err());
        assert_eq!(serde_json::to_value(&cfg).unwrap(), before);
        cfg.set_key(key, json!({"only":first})).unwrap();
        assert_eq!(
            cfg.setting_value(key).unwrap(),
            Some(json!({"only":expected_first}))
        );
        cfg.set_key(key, json!({})).unwrap();
        assert_eq!(cfg.setting_value(key).unwrap(), Some(json!({})));
    }
    for blocked in ["provider.extra_headers", "relay", "tools", "provider.model"] {
        assert!(cfg.merge_key(blocked, json!({"x":1})).is_err());
    }
    assert!(cfg.merge_key("provider.prices", json!(null)).is_err());
    assert!(cfg.set_key("provider.prices.", json!({})).is_err());
    assert!(cfg
        .set_key("provider.extra_headers.secret", json!("x"))
        .is_err());
    assert!(formless_core::config::is_model_setting(
        "provider.model_context_tokens.vendor/model.4.5"
    ));
    assert!(!formless_core::config::is_model_setting(
        "provider.model.typo"
    ));
    assert!(!formless_core::config::is_model_setting(
        "provider.prices.model.4.5"
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_map_merges_and_entry_deletion_survive_save_reload() {
    use serde_json::json;
    let base = std::env::temp_dir().join(format!("fl-map-{}", uuid::Uuid::new_v4()));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: "map".into(),
    };
    let mut cfg = Config::default();
    cfg.set_key("provider.model_context_tokens", json!({"original": 500}))
        .unwrap();
    cfg.save(&paths).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let mut tasks = Vec::new();
    for i in 0..8 {
        let d = daemon.clone();
        tasks.push(tokio::spawn(async move {
            d.handle(Request::MergeSetting {
                key: "provider.model_context_tokens".into(),
                value: json!({format!("model.{i}"): 1000+i}),
            })
            .await
            .unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let saved = Config::load_file_only(&paths).unwrap();
    assert_eq!(saved.provider.model_context_tokens.len(), 9);
    for i in 0..8 {
        assert_eq!(
            saved.provider.model_context_tokens[&format!("model.{i}")],
            1000 + i
        );
    }
    daemon
        .handle(Request::SetSetting {
            key: "provider.model_context_tokens.model.3".into(),
            value: json!(null),
        })
        .await
        .unwrap();
    daemon
        .handle(Request::MergeSetting {
            key: "provider.model_context_tokens".into(),
            value: json!({"model.4":null}),
        })
        .await
        .unwrap();
    let saved = Config::load_file_only(&paths).unwrap();
    assert_eq!(saved.provider.model_context_tokens.len(), 7);
    assert_eq!(saved.provider.model_context_tokens["original"], 500);
    assert!(!saved.provider.model_context_tokens.contains_key("model.3"));
    assert!(!saved.provider.model_context_tokens.contains_key("model.4"));
    let before = std::fs::read(paths.config_file()).unwrap();
    assert!(daemon
        .handle(Request::MergeSetting {
            key: "provider.model_context_tokens".into(),
            value: json!({"original":null,"bad":"oops"})
        })
        .await
        .is_err());
    assert_eq!(std::fs::read(paths.config_file()).unwrap(), before);
    daemon
        .handle(Request::SetSetting {
            key: "provider.model_context_tokens".into(),
            value: json!({}),
        })
        .await
        .unwrap();
    assert!(Config::load_file_only(&paths)
        .unwrap()
        .provider
        .model_context_tokens
        .is_empty());
    drop(daemon);
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn set_key_validates_types_keys_and_the_allow_list() {
    let mut c = Config::default();
    c.set_key("tools.inline_limit", serde_json::json!(12))
        .unwrap();
    assert_eq!(c.tools.inline_limit, 12);
    c.set_key("provider.reasoning_effort", serde_json::json!("high"))
        .unwrap();
    assert_eq!(c.provider.reasoning_effort.as_deref(), Some("high"));
    c.set_key("provider.reasoning_effort", serde_json::Value::Null)
        .unwrap();
    assert_eq!(c.provider.reasoning_effort, None);
    c.set_key("provider.fallback_models", serde_json::json!(["a", "b"]))
        .unwrap();
    assert_eq!(c.provider.fallback_models, ["a", "b"]);
    c.set_key("provider.utility_model", serde_json::json!("cheap"))
        .unwrap();
    assert_eq!(c.provider.utility_model.as_deref(), Some("cheap"));
    assert!(c
        .set_key("provider.utility_model", serde_json::json!(1))
        .is_err());
    c.set_key("provider.utility_model", serde_json::Value::Null)
        .unwrap();
    assert_eq!(c.provider.utility_model, None);
    assert!(
        c.set_key("tools.inline_limit", serde_json::json!("lots"))
            .is_err(),
        "type checked"
    );
    c.set_key("provider.api_style", serde_json::json!("responses"))
        .unwrap();
    assert_eq!(c.provider.api_style, "responses");
    let err = c
        .set_key("provider.tool_mode", serde_json::json!("magic"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("one of: native, prompt"), "{err}");
    assert!(c
        .set_key("provider.api_style", serde_json::json!(1))
        .is_err());
    let unknown = c
        .set_key("tools.inline_limitt", serde_json::json!(3))
        .unwrap_err()
        .to_string();
    let unknown_null = c
        .set_key("tools.inline_limitt", serde_json::Value::Null)
        .unwrap_err()
        .to_string();
    assert_eq!(unknown_null, unknown);
    c.set_key(
        "provider.model_context_tokens.unused",
        serde_json::Value::Null,
    )
    .unwrap();
    assert!(c
        .setting_value("provider.model_context_tokens.unused")
        .unwrap()
        .is_none());
    c.set_key("provider.api_style", serde_json::json!("Responses"))
        .unwrap();
    assert_eq!(c.provider.api_style, "responses");
    c.set_key("tools.search", serde_json::json!("KEYWORD"))
        .unwrap();
    assert_eq!(c.tools.search, "keyword");
    c.set_key("naming.model", serde_json::json!("LFM2.5-350M"))
        .unwrap();
    assert_eq!(c.naming.model, "lfm2.5-350m");
    for blocked in [
        "provider.base_url",
        "provider.extra_headers",
        "relay.enabled",
        "hooks",
        "mcp.servers",
        "provider.auth.mode",
    ] {
        assert!(
            c.set_key(blocked, serde_json::json!("x")).is_err(),
            "{blocked}"
        );
    }
}

#[test]
fn tui_language_accepts_regional_locale_tags() {
    let mut config = Config::default();
    config
        .set_key("tui.language", serde_json::json!("th-TH"))
        .unwrap();
    assert_eq!(config.tui.language, "th-TH");
    config
        .set_key("tui.language", serde_json::json!("th_TH.UTF-8"))
        .unwrap();
    assert_eq!(config.tui.language, "th_TH.UTF-8");
    config
        .set_key("tui.language", serde_json::json!(" th-TH "))
        .unwrap();
    assert_eq!(config.tui.language, " th-TH ");
    let error = config
        .set_key("tui.language", serde_json::json!("fr-FR"))
        .unwrap_err();
    assert!(error.to_string().contains("must be one of"));
    assert!(config
        .set_key("tui.language", serde_json::json!("th-"))
        .is_err());
    assert!(config
        .set_key("tui.language", serde_json::json!("th-TH.bad!"))
        .is_err());
    assert!(config
        .set_key("tui.language", serde_json::json!("th-TH.UTF-8@bad!"))
        .is_err());
    assert!(config
        .set_key("tui.language", serde_json::json!("th-.UTF-8"))
        .is_err());
}

#[test]
fn provider_model_meta_default_setter_and_validation() {
    use serde_json::json;

    let mut cfg = Config::default();
    assert!(cfg.provider.model_meta.is_empty());

    let configured = json!({
        "gpt-5-custom": {"vision":true,"tools":false,"efforts":["xhigh"]}
    });
    cfg.set_key("provider.model_meta", configured.clone())
        .unwrap();
    assert_eq!(
        cfg.setting_value("provider.model_meta").unwrap(),
        Some(configured)
    );

    let before = cfg.provider.model_meta.clone();
    assert!(cfg
        .set_key("provider.model_meta.gpt-5-custom", json!({"vision":"true"}))
        .is_err());
    assert_eq!(cfg.provider.model_meta, before);

    let entry = json!({"vision":false,"tools":true,"efforts":["ultra"]});
    cfg.set_key("provider.model_meta.vendor/qwen2.5", entry.clone())
        .unwrap();
    assert_eq!(
        cfg.setting_value("provider.model_meta.vendor/qwen2.5")
            .unwrap(),
        Some(entry)
    );
    assert!(formless_core::config::is_model_setting(
        "provider.model_meta.vendor/qwen2.5"
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_writes_the_file_without_env_overrides() {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-set-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-set-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    let mut cfg = Config::default();
    cfg.provider.model = "file-model".into();
    cfg.save(&paths).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let r = daemon
        .handle(Request::SetSetting {
            key: "tui.multi_pane".into(),
            value: serde_json::json!(true),
        })
        .await
        .unwrap();
    assert_eq!(r["restart_required"], false);
    assert_eq!(r["applies"], "now");
    // A key the TUI only reads when it starts says so.
    let r = daemon
        .handle(Request::SetSetting {
            key: "tui.on_start".into(),
            value: serde_json::json!("new"),
        })
        .await
        .unwrap();
    assert_eq!(r["applies"], "on_tui_start");
    let summary = daemon.handle(Request::GetSettings).await.unwrap();
    assert_eq!(summary["tui"]["on_start"], "new");
    assert!(summary["on_tui_start"]
        .as_array()
        .unwrap()
        .iter()
        .any(|k| k == "tui.screen_reader"));
    // Spending limits are settable: a decimal, then cleared with null.
    for value in [serde_json::json!(2.5), serde_json::Value::Null] {
        daemon
            .handle(Request::SetSetting {
                key: "limits.daily_usd".into(),
                value: value.clone(),
            })
            .await
            .unwrap();
        let limit = Config::load_file_only(&paths).unwrap().limits.daily_usd;
        assert_eq!(limit, value.as_f64());
    }
    let saved = Config::load_file_only(&paths).unwrap();
    assert!(saved.tui.multi_pane);
    assert_eq!(saved.provider.model, "file-model");
    assert!(daemon
        .handle(Request::SetSetting {
            key: "provider.base_url".into(),
            value: serde_json::json!("http://evil")
        })
        .await
        .is_err());
    assert_eq!(
        daemon.handle(Request::GetSettings).await.unwrap()["tui"]["multi_pane"],
        true
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_grants_show_in_tool_detail_and_revoke_per_item() {
    use formless_runtime::Capabilities;
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-grant-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-grant-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    Config::default().save(&paths).unwrap();
    let store = formless_core::Store::open(&paths.db_file()).unwrap();
    let caps = Capabilities::parse(&["net:a.example".into(), "net:b.example".into()]).unwrap();
    let (tool, _) = store
        .create_tool_version(
            "fetcher",
            "d",
            "{}",
            "{}",
            "function run(i){return i;}",
            &caps,
            64,
            "agent",
        )
        .unwrap();
    store.set_approval(&tool.id, &caps, 64).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let detail = daemon
        .handle(Request::GetTool {
            id: tool.id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        detail["approval"]["capabilities"],
        serde_json::json!(["net:a.example", "net:b.example"])
    );
    daemon
        .handle(Request::RevokeApproval {
            tool_id: tool.id.clone(),
            capability: Some("net:a.example".into()),
        })
        .await
        .unwrap();
    let detail = daemon
        .handle(Request::GetTool {
            id: tool.id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        detail["approval"]["capabilities"],
        serde_json::json!(["net:b.example"])
    );
    assert!(daemon
        .handle(Request::RevokeApproval {
            tool_id: tool.id.clone(),
            capability: Some("net:zzz".into())
        })
        .await
        .is_err());
    daemon
        .handle(Request::RevokeApproval {
            tool_id: tool.id.clone(),
            capability: None,
        })
        .await
        .unwrap();
    let detail = daemon
        .handle(Request::GetTool {
            id: tool.id.clone(),
        })
        .await
        .unwrap();
    assert!(detail["approval"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn session_delete_has_an_undo_window() {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-undo-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-undo-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    let mut cfg = Config::default();
    cfg.daemon.delete_undo_secs = 1;
    cfg.save(&paths).unwrap();
    let store = formless_core::Store::open(&paths.db_file()).unwrap();
    let id = store.create_session(Some("keep me?".into())).unwrap().id;
    store
        .append_message(&id, "user", "a searchable phrase")
        .unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let listed = |d: Arc<formless_core::daemon::Daemon>| async move {
        d.handle(Request::ListSessions)
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len()
    };
    let r = daemon
        .handle(Request::DeleteSession { id: id.clone() })
        .await
        .unwrap();
    assert_eq!(
        (r["deleted"].as_bool(), r["undo_secs"].as_u64()),
        (Some(true), Some(1))
    );
    assert_eq!(listed(daemon.clone()).await, 0, "hidden at once");
    assert!(store.search_sessions("searchable", 10).unwrap().is_empty());
    assert!(daemon
        .handle(Request::GetSession { id: id.clone() })
        .await
        .is_err());
    daemon
        .handle(Request::RestoreSession { id: id.clone() })
        .await
        .unwrap();
    assert_eq!(listed(daemon.clone()).await, 1, "undo brings it back");

    daemon
        .handle(Request::DeleteSession { id: id.clone() })
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
    assert!(
        store.get_session(&id).unwrap().is_none(),
        "gone after the window"
    );
    assert!(daemon.handle(Request::RestoreSession { id }).await.is_err());
}

/// Settings changed at the same time all survive: edits are serialised
/// (#1101).
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_settings_changes_all_survive() {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-setc-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-setc-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    Config::default().save(&paths).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let keys = [
        ("tui.multi_pane", serde_json::json!(true)),
        ("limits.daily_usd", serde_json::json!(3.0)),
        ("limits.run_usd", serde_json::json!(1.0)),
        ("tui.on_start", serde_json::json!("new")),
    ];
    for _ in 0..5 {
        let tasks: Vec<_> = keys
            .iter()
            .map(|(k, v)| {
                let (d, key, value) = (daemon.clone(), k.to_string(), v.clone());
                tokio::spawn(async move { d.handle(Request::SetSetting { key, value }).await })
            })
            .collect();
        for t in tasks {
            t.await.unwrap().unwrap();
        }
    }
    let saved = Config::load_file_only(&paths).unwrap();
    assert!(saved.tui.multi_pane);
    assert_eq!(saved.limits.daily_usd, Some(3.0));
    assert_eq!(saved.limits.run_usd, Some(1.0));
    assert_eq!(saved.tui.on_start, "new");
}
