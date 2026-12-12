//! Former hidden constants are settings (SPEC §13).

#[path = "support/env.rs"]
mod credential_env;

use formless_core::{Config, Paths, Store};
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread")]
async fn nesting_and_sleep_limits_come_from_config() {
    let _env = credential_env::EnvGuard::isolated();
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-lim-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-lim-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    let mut cfg = Config::default();
    cfg.tools.max_tool_depth = 2;
    cfg.tools.max_sleep_secs = 1;
    cfg.save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let sid = store.create_session(None).unwrap().id;
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let mk = |name: &str, js: &str| {
        serde_json::json!({"name": name, "description": "d", "input_schema": {"type": "object"},
            "output_schema": {}, "implementation_js": js, "capabilities": []})
    };
    daemon
        .call_tool_direct(
            &sid,
            "create_tool",
            mk(
                "recurse",
                "function run(i){ return tools.call('recurse', {}); }",
            ),
        )
        .await;
    let r = daemon
        .call_tool_direct(&sid, "recurse", serde_json::json!({}))
        .await;
    assert!(r.contains("tools.max_tool_depth (2)"), "{r}");

    let rejected = daemon
        .call_tool_direct(
            &sid,
            "create_tool",
            mk(
                "napper",
                "async function run(i){ await sleep(5000); return {}; }",
            ),
        )
        .await;
    assert!(rejected.contains("tools.max_sleep_secs"), "{rejected}");
    assert!(rejected.contains("5000 exceeds limit 1000"), "{rejected}");
    let created = daemon
        .call_tool_direct(
            &sid,
            "create_tool",
            mk(
                "allowed_napper",
                "async function run(i){ await sleep(10); return {}; }",
            ),
        )
        .await;
    assert!(!created.starts_with("error"), "{created}");
    let started = std::time::Instant::now();
    let r = daemon
        .call_tool_direct(&sid, "allowed_napper", serde_json::json!({}))
        .await;
    assert!(!r.starts_with("error"), "{r}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "allowed sleep completes"
    );
}

#[test]
fn yes_no_env_vars_accept_the_usual_spellings_and_reject_others() {
    let _env = credential_env::EnvGuard::isolated();
    use formless_core::config::env_flag;
    let var = "FORMLESS_TEST_FLAG_7531";
    for (v, want) in [("1", true), ("TRUE", true), ("yes", true), ("on", true)] {
        _env.set(var, v);
        assert_eq!(env_flag(var).unwrap(), Some(want), "{v}");
    }
    for v in ["0", "false", "No", "off"] {
        _env.set(var, v);
        assert_eq!(env_flag(var).unwrap(), Some(false), "{v}");
    }
    _env.set(var, "");
    assert_eq!(env_flag(var).unwrap(), None);
    _env.set(var, "maybe");
    assert!(env_flag(var).is_err());
    _env.remove(var);
    assert_eq!(env_flag(var).unwrap(), None);
}

#[test]
fn trusted_folders_match_by_components_on_every_os_shape() {
    let _env = credential_env::EnvGuard::isolated();
    let sec = formless_core::config::SecurityCfg {
        trusted_paths: vec![
            "/home/me/code/app/".into(),
            r"C:\Code\App".into(),
            r"\\server\share\proj".into(),
            "relative/dir".into(),
            "/".into(),
            r"C:\".into(),
            "/home/me/../etc".into(),
        ],
        ..Default::default()
    };
    let (ok, dropped) = sec.roots_checked();
    assert_eq!(ok.len(), 3, "{ok:?}");
    assert_eq!(dropped.len(), 4, "{dropped:?}");
    assert!(sec.path_trusted("/home/me/code/app/src/main.rs"));
    assert!(!sec.path_trusted("/home/me/code/app-secrets/x"));
    assert!(!sec.path_trusted("/home/me/code/app/../../.ssh/id"));
    assert!(
        sec.path_trusted(r"c:\code\app\out.txt"),
        "drive paths ignore case"
    );
    assert!(
        sec.path_trusted("C:/Code/App/sub/out.txt"),
        "either separator"
    );
    assert!(!sec.path_trusted(r"C:\Code\Apple\x"));
    assert!(sec.path_trusted(r"\\server\share\proj\a.txt"));
    assert!(!sec.path_trusted(r"\\server\share\other"));
}

fn load_handwritten_config(text: &str) -> anyhow::Result<Config> {
    let path = std::env::temp_dir().join(format!(
        "formless-config-validation-{}.toml",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, text)?;
    let result = Config::load_from(&path);
    let _ = std::fs::remove_file(path);
    result
}

fn assert_config_error(error: impl ToString, key: &str, value: &str, range: &str) {
    let error = error.to_string();
    assert!(error.contains(key), "{error}");
    assert!(error.contains(value), "{error}");
    assert!(error.contains(range), "{error}");
}

#[test]
fn set_key_rejects_out_of_range_configuration_values() {
    let _env = credential_env::EnvGuard::isolated();
    use serde_json::{json, Value};

    let cases: [(&str, Value, &str, &str, &str); 21] = [
        (
            "provider.routing_quality_bar",
            json!(1.1),
            "provider.routing_quality_bar",
            "1.1",
            "[0, 1]",
        ),
        (
            "metrics.trigger_success_below",
            json!(-0.1),
            "metrics.trigger_success_below",
            "-0.1",
            "[0, 1]",
        ),
        (
            "tools.task_quality_bar",
            json!(1.1),
            "tools.task_quality_bar",
            "1.1",
            "[0, 1]",
        ),
        (
            "tools.task_explore_rate",
            json!(-0.1),
            "tools.task_explore_rate",
            "-0.1",
            "[0, 1]",
        ),
        (
            "skills.min_success_rate",
            json!(1.1),
            "skills.min_success_rate",
            "1.1",
            "[0, 1]",
        ),
        (
            "compaction.trigger_fraction",
            json!(0.0),
            "compaction.trigger_fraction",
            "0",
            "(0, 1]",
        ),
        (
            "optimiser.replay_significance",
            json!(0.06),
            "optimiser.replay_significance",
            "0.06",
            "(0, 0.05]",
        ),
        (
            "optimiser.replay_pool_limit",
            json!(1),
            "optimiser.replay_pool_limit",
            "1",
            "2..=512",
        ),
        (
            "optimiser.replay_holdout_percent",
            json!(9),
            "optimiser.replay_holdout_percent",
            "9",
            "10..=90",
        ),
        (
            "optimiser.replay_min_holdout",
            json!(1),
            "optimiser.replay_min_holdout",
            "1",
            "2..=512",
        ),
        (
            "limits.daily_usd",
            json!(-1.0),
            "limits.daily_usd",
            "-1",
            ">= 0",
        ),
        (
            "limits.run_usd",
            json!(-1.0),
            "limits.run_usd",
            "-1",
            ">= 0",
        ),
        (
            "limits.forecast_confirm_usd",
            json!(-1.0),
            "limits.forecast_confirm_usd",
            "-1",
            ">= 0",
        ),
        (
            "provider.prices",
            json!({"fixture": {"input": -1.0}}),
            "provider.prices.fixture.input",
            "-1",
            ">= 0",
        ),
        (
            "provider.prices",
            json!({"fixture": {"output": -1.0}}),
            "provider.prices.fixture.output",
            "-1",
            ">= 0",
        ),
        (
            "provider.prices",
            json!({"fixture": {"cached_input": -1.0}}),
            "provider.prices.fixture.cached_input",
            "-1",
            ">= 0",
        ),
        (
            "provider.prices",
            json!({"fixture": {"cache_write_input": -1.0}}),
            "provider.prices.fixture.cache_write_input",
            "-1",
            ">= 0",
        ),
        (
            "provider.context_tokens",
            json!(0),
            "provider.context_tokens",
            "0",
            ">= 1",
        ),
        (
            "provider.model_context_tokens.fixture",
            json!(0),
            "provider.model_context_tokens.fixture",
            "0",
            ">= 1",
        ),
        (
            "optimiser.promotion_margin_points",
            json!(101),
            "optimiser.promotion_margin_points",
            "101",
            "<= 100",
        ),
        (
            "tools.default_memory_mb",
            json!(4097),
            "tools.default_memory_mb",
            "4097",
            "tools.max_memory_mb",
        ),
    ];

    for (key, value, error_key, bad_value, range) in cases {
        let mut config = Config::default();
        let error = config.set_key(key, value).unwrap_err();
        assert_config_error(error, error_key, bad_value, range);
    }
}

#[test]
fn file_load_rejects_out_of_range_and_non_finite_values() {
    let _env = credential_env::EnvGuard::isolated();
    let cases = [
        (
            "[provider]\nrouting_quality_bar = 1.1\n",
            "provider.routing_quality_bar",
            "1.1",
            "[0, 1]",
        ),
        (
            "[metrics]\ntrigger_success_below = -0.1\n",
            "metrics.trigger_success_below",
            "-0.1",
            "[0, 1]",
        ),
        (
            "[tools]\ntask_quality_bar = 1.1\n",
            "tools.task_quality_bar",
            "1.1",
            "[0, 1]",
        ),
        (
            "[tools]\ntask_explore_rate = -0.1\n",
            "tools.task_explore_rate",
            "-0.1",
            "[0, 1]",
        ),
        (
            "[skills]\nmin_success_rate = 1.1\n",
            "skills.min_success_rate",
            "1.1",
            "[0, 1]",
        ),
        (
            "[compaction]\ntrigger_fraction = 0.0\n",
            "compaction.trigger_fraction",
            "0",
            "(0, 1]",
        ),
        (
            "[optimiser]\nreplay_significance = 0.06\n",
            "optimiser.replay_significance",
            "0.06",
            "(0, 0.05]",
        ),
        (
            "[optimiser]\nreplay_pool_limit = 1\n",
            "optimiser.replay_pool_limit",
            "1",
            "2..=512",
        ),
        (
            "[optimiser]\nreplay_holdout_percent = 9\n",
            "optimiser.replay_holdout_percent",
            "9",
            "10..=90",
        ),
        (
            "[optimiser]\nreplay_min_holdout = 1\n",
            "optimiser.replay_min_holdout",
            "1",
            "2..=512",
        ),
        (
            "[limits]\ndaily_usd = -1.0\n",
            "limits.daily_usd",
            "-1",
            ">= 0",
        ),
        ("[limits]\nrun_usd = -1.0\n", "limits.run_usd", "-1", ">= 0"),
        (
            "[limits]\nforecast_confirm_usd = -1.0\n",
            "limits.forecast_confirm_usd",
            "-1",
            ">= 0",
        ),
        (
            "[limits]\ndaily_usd = nan\n",
            "limits.daily_usd",
            "NaN",
            ">= 0",
        ),
        ("[limits]\nrun_usd = inf\n", "limits.run_usd", "inf", ">= 0"),
        (
            "[provider.prices.fixture]\ninput = -1.0\n",
            "provider.prices.fixture.input",
            "-1",
            ">= 0",
        ),
        (
            "[provider.prices.fixture]\noutput = -1.0\n",
            "provider.prices.fixture.output",
            "-1",
            ">= 0",
        ),
        (
            "[provider.prices.fixture]\ncached_input = nan\n",
            "provider.prices.fixture.cached_input",
            "NaN",
            ">= 0",
        ),
        (
            "[provider.prices.fixture]\ncache_write_input = inf\n",
            "provider.prices.fixture.cache_write_input",
            "inf",
            ">= 0",
        ),
        (
            "[providers.remote.prices.fixture]\ninput = -1.0\n",
            "providers.remote.prices.fixture.input",
            "-1",
            ">= 0",
        ),
        (
            "[provider]\ncontext_tokens = 0\n",
            "provider.context_tokens",
            "0",
            ">= 1",
        ),
        (
            "[provider.model_context_tokens]\nfixture = 0\n",
            "provider.model_context_tokens.fixture",
            "0",
            ">= 1",
        ),
        (
            "[optimiser]\npromotion_margin_points = 101\n",
            "optimiser.promotion_margin_points",
            "101",
            "<= 100",
        ),
        (
            "[tools]\ndefault_memory_mb = 4097\n",
            "tools.default_memory_mb",
            "4097",
            "tools.max_memory_mb",
        ),
    ];

    for (text, key, bad_value, range) in cases {
        let error = load_handwritten_config(text).unwrap_err();
        assert_config_error(error, key, bad_value, range);
    }
}

#[test]
fn string_enums_share_choices_and_normalize_case() {
    let _env = credential_env::EnvGuard::isolated();
    use serde_json::json;

    let mut config = Config::default();
    config
        .set_key("provider.api_style", json!("Responses"))
        .unwrap();
    config.set_key("tools.search", json!("KEYWORD")).unwrap();
    config
        .set_key("naming.model", json!("LFM2.5-350M"))
        .unwrap();
    assert_eq!(config.provider.api_style, "responses");
    assert_eq!(config.tools.search, "keyword");
    assert_eq!(config.naming.model, "lfm2.5-350m");

    for (key, value, bad_value, choices) in [
        (
            "provider.api_style",
            json!("respons"),
            "respons",
            "chat, responses, anthropic",
        ),
        ("tools.search", json!("bm52"), "bm52", "bm25, keyword"),
        (
            "naming.model",
            json!("missing-model"),
            "missing-model",
            "qwen2.5-0.5b, lfm2.5-350m",
        ),
    ] {
        let error = Config::default().set_key(key, value).unwrap_err();
        assert_config_error(error, key, bad_value, choices);
    }

    let config = load_handwritten_config(
        r#"
[provider]
api_style = "Responses"
image_detail = "HIGH"

[provider.auth]
mode = "OAuth"

[tools]
search = "KEYWORD"

[naming]
model = "LFM2.5-350M"

[[hooks]]
event = "PRE_TOOL"
run_tool = "policy"

[mcp.servers.fixture]
transport = "HTTP"
"#,
    )
    .unwrap();
    assert_eq!(config.provider.api_style, "responses");
    assert_eq!(config.provider.auth.mode, "oauth");
    assert_eq!(config.provider.image_detail, "high");
    assert_eq!(config.tools.search, "keyword");
    assert_eq!(config.naming.model, "lfm2.5-350m");
    assert_eq!(config.hooks[0].event, "pre_tool");
    assert_eq!(config.mcp.servers["fixture"].transport, "http");

    for (text, key, bad_value, choices) in [
        (
            "[provider]\napi_style = \"respons\"\n",
            "provider.api_style",
            "respons",
            "chat, responses, anthropic",
        ),
        (
            "[provider.auth]\nmode = \"subscription\"\n",
            "provider.auth.mode",
            "subscription",
            "api_key, oauth",
        ),
        (
            "[tools]\nsearch = \"bm52\"\n",
            "tools.search",
            "bm52",
            "bm25, keyword",
        ),
        (
            "[[hooks]]\nevent = \"pre-tool\"\n",
            "hooks[0].event",
            "pre-tool",
            "pre_tool, post_tool, run_end",
        ),
        (
            "[naming]\nmodel = \"missing-model\"\n",
            "naming.model",
            "missing-model",
            "qwen2.5-0.5b, lfm2.5-350m",
        ),
        (
            "[mcp.servers.fixture]\ntransport = \"ipc\"\n",
            "mcp.servers.fixture.transport",
            "ipc",
            "stdio, http",
        ),
    ] {
        let error = load_handwritten_config(text).unwrap_err();
        assert_config_error(error, key, bad_value, choices);
    }
}

#[test]
fn hook_load_errors_identify_the_invalid_entry() {
    let _env = credential_env::EnvGuard::isolated();
    let first = "[[hooks]]\nevent = 'pre_tool'\nrun_tool = 'policy'\n";
    for (entry, reason) in [
        ("event = 'pre_tool'", "exactly one"),
        (
            "event = 'post_tool'\nrun_tool = 'policy'\ncommand = ['helper']",
            "exactly one",
        ),
        ("event = 'pre_tool'\nrun_tool = ' '", "must name a Tool"),
        ("event = 'pre_tool'\ncommand = ['', 'arg']", "program name"),
        (
            "event = 'run_end'\nrun_tool = 'policy'\ntool = '*'",
            "filters",
        ),
        (
            "event = 'run_end'\ncommand = ['helper']\ncapability = 'net'",
            "filters",
        ),
    ] {
        let text = format!("{first}[[hooks]]\n{entry}\n");
        let error = format!("{:#}", load_handwritten_config(&text).unwrap_err());
        assert!(
            error.contains("hooks[1]") && error.contains(reason),
            "{error}"
        );
    }
}

#[test]
fn validation_accepts_documented_boundaries() {
    let _env = credential_env::EnvGuard::isolated();
    use serde_json::json;

    let mut config = Config::default();
    for (key, value) in [
        ("provider.routing_quality_bar", json!(0.0)),
        ("metrics.trigger_success_below", json!(1.0)),
        ("tools.task_quality_bar", json!(0.0)),
        ("tools.task_explore_rate", json!(1.0)),
        ("skills.min_success_rate", json!(0.0)),
        ("compaction.trigger_fraction", json!(1.0)),
        ("limits.daily_usd", json!(0.0)),
        ("limits.run_usd", json!(0.0)),
        ("limits.forecast_confirm_usd", json!(0.0)),
        ("optimiser.promotion_margin_points", json!(100)),
        ("optimiser.replay_significance", json!(0.05)),
        ("optimiser.replay_pool_limit", json!(512)),
        ("optimiser.replay_holdout_percent", json!(90)),
        ("optimiser.replay_min_holdout", json!(512)),
        ("provider.context_tokens", json!(1)),
        ("provider.model_context_tokens.fixture", json!(1)),
        ("tools.default_memory_mb", json!(4096)),
    ] {
        config.set_key(key, value).unwrap();
    }
    config
        .set_key(
            "provider.prices",
            json!({"fixture": {"input": 0.0, "output": 0.0, "cached_input": 0.0, "cache_write_input": 0.0}}),
        )
        .unwrap();

    let loaded = load_handwritten_config(
        r#"
[provider]
routing_quality_bar = 1.0
context_tokens = 1

[provider.model_context_tokens]
fixture = 1

[provider.prices.fixture]
input = 0.0
output = 0.0
cached_input = 0.0
cache_write_input = 0.0

[limits]
daily_usd = 0.0
run_usd = 0.0
forecast_confirm_usd = 0.0

[metrics]
trigger_success_below = 0.0

[tools]
task_quality_bar = 1.0
task_explore_rate = 0.0
default_memory_mb = 4096
max_memory_mb = 4096

[skills]
min_success_rate = 1.0

[compaction]
trigger_fraction = 1.0

[optimiser]
promotion_margin_points = 100
replay_significance = 0.05
replay_pool_limit = 512
replay_holdout_percent = 90
replay_min_holdout = 512
"#,
    )
    .unwrap();
    assert_eq!(loaded.tools.default_memory_mb, loaded.tools.max_memory_mb);
}
