#[path = "support/env.rs"]
mod credential_env;

use formless_core::daemon::Daemon;
use formless_core::storage::Store;
use formless_core::tools as toolreg;
use formless_core::{Config, Paths};
use formless_runtime::{execute, Capabilities, ExecRequest, HostMode, NoHostOps};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const HELPER_ARGS: &[&str] = &[
    "--exact",
    "process_output_schema_fixture",
    "--ignored",
    "--nocapture",
];
const CHILD_MODE_ENV: &str = "FL_PROCESS_OUTPUT_CHILD_MODE";
const CHILD_MODE_TOKEN: &str = "formless-process-output-schema-child-v1";
const TOOL_CODE: &str = "function run(i) { return process.run(i.cmd, i.args, {env:i.env}); }";

struct TempProfile(PathBuf);

impl Drop for TempProfile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_paths() -> (TempProfile, Paths) {
    let base =
        std::env::temp_dir().join(format!("fl-process-output-schema-{}", uuid::Uuid::new_v4()));
    let cleanup = TempProfile(base.clone());
    let paths = Paths::from_dirs(base.join("data"), base.join("config")).unwrap();
    (cleanup, paths)
}

fn strict_schema(include_cap_flags: bool, include_dry_run: bool) -> Value {
    let mut properties = serde_json::Map::new();
    for field in [
        "code",
        "signal",
        "stdout",
        "stderr",
        "timed_out",
        "killed",
        "truncated",
    ] {
        properties.insert(field.to_string(), json!({}));
    }
    if include_cap_flags {
        properties.insert("stdout_cap_truncated".into(), json!({"type": "boolean"}));
        properties.insert("stderr_cap_truncated".into(), json!({"type": "boolean"}));
    }
    if include_dry_run {
        properties.insert("dry_run".into(), json!({"type": "boolean"}));
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": ["code", "signal", "stdout", "stderr", "timed_out", "killed", "truncated"],
        "additionalProperties": false
    })
}

fn draft_args(name: &str, executable: &str, output_schema: Value) -> Value {
    json!({
        "name": name,
        "description": "Return a process result",
        "implementation_js": TOOL_CODE,
        "input_schema": {
            "type": "object",
            "properties": {
                "cmd": {"type": "string"},
                "args": {"type": "array", "items": {"type": "string"}},
                "env": {
                    "type": "object",
                    "properties": {"FL_PROCESS_OUTPUT_CHILD_MODE": {"type": "string"}},
                    "required": ["FL_PROCESS_OUTPUT_CHILD_MODE"]
                }
            },
            "required": ["cmd", "args", "env"]
        },
        "output_schema": output_schema,
        "capabilities": [
            format!("process:{executable}"),
            format!("env:{CHILD_MODE_ENV}")
        ],
        "input": {
            "cmd": executable,
            "args": HELPER_ARGS,
            "env": {"FL_PROCESS_OUTPUT_CHILD_MODE": CHILD_MODE_TOKEN}
        }
    })
}

async fn test_tool(daemon: &Arc<Daemon>, session: &str, args: Value) -> Value {
    let text = daemon.call_tool_direct(session, "test_tool", args).await;
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

fn is_private_child() -> bool {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let expected = HELPER_ARGS
        .iter()
        .map(|arg| (*arg).to_string())
        .collect::<Vec<_>>();
    args == expected && std::env::var(CHILD_MODE_ENV).ok().as_deref() == Some(CHILD_MODE_TOKEN)
}

#[test]
#[ignore = "private child used by process output schema tests"]
fn process_output_schema_fixture() {
    if !is_private_child() {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(b"schema-stdout").unwrap();
    stdout.flush().unwrap();
    drop(stdout);
    let mut stderr = std::io::stderr().lock();
    stderr.write_all(b"schema-stderr").unwrap();
    stderr.flush().unwrap();
    std::process::exit(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_validates_live_process_results_against_strict_schemas() {
    let _env = credential_env::EnvGuard::isolated();
    let (_temp_profile, paths) = temp_paths();
    let mut config = Config::default();
    config.security.secure = false;
    config.save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let session = store.create_session(None).unwrap().id;
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let rejected = test_tool(
        &daemon,
        &session,
        draft_args(
            "process_output_missing_flags",
            &executable,
            strict_schema(false, true),
        ),
    )
    .await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["stage"], "output_validation", "{rejected}");
    assert_eq!(rejected["output"]["stdout_cap_truncated"], false);
    assert_eq!(rejected["output"]["stderr_cap_truncated"], false);
    assert!(rejected["error"]
        .as_str()
        .unwrap()
        .contains("stdout_cap_truncated"));
    assert!(rejected["error"]
        .as_str()
        .unwrap()
        .contains("stderr_cap_truncated"));

    let schema = strict_schema(true, true);
    let accepted = test_tool(
        &daemon,
        &session,
        draft_args("process_output_declared_flags", &executable, schema.clone()),
    )
    .await;
    assert_eq!(accepted["ok"], true, "{accepted}");
    assert_eq!(accepted["output_matches_schema"], true);
    assert!(accepted["output"]["stdout"]
        .as_str()
        .unwrap()
        .contains("schema-stdout"));
    assert!(accepted["output"]["stderr"]
        .as_str()
        .unwrap()
        .contains("schema-stderr"));
    assert_eq!(accepted["output"]["stdout_cap_truncated"], false);
    assert_eq!(accepted["output"]["stderr_cap_truncated"], false);
    assert!(accepted["output"].get("dry_run").is_none());

    let validator = toolreg::compile_schema(&schema).unwrap();
    let minimal = json!({
        "code": 0,
        "signal": null,
        "stdout": "",
        "stderr": "",
        "timed_out": false,
        "killed": false,
        "truncated": false
    });
    toolreg::validate_against(&validator, &minimal).unwrap();
    let mut required_schema = schema.clone();
    required_schema["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("stdout_cap_truncated"));
    let required_validator = toolreg::compile_schema(&required_schema).unwrap();
    assert!(toolreg::validate_against(&required_validator, &minimal)
        .unwrap_err()
        .contains("stdout_cap_truncated"));

    let req = ExecRequest {
        code: TOOL_CODE.into(),
        input: json!({
            "cmd": executable,
            "args": HELPER_ARGS,
            "env": {"FL_PROCESS_OUTPUT_CHILD_MODE": CHILD_MODE_TOKEN}
        }),
        output_schema: Some(schema.clone()),
        caps: Capabilities::parse(&[
            format!("process:{}", std::env::current_exe().unwrap().display()),
            format!("env:{CHILD_MODE_ENV}"),
        ])
        .unwrap(),
        memory_mb: 64,
        mode: HostMode::DryRun,
        cancel: Arc::new(AtomicBool::new(false)),
        overlay: None,
        activity: None,
        modules: Default::default(),
    };
    let stub = execute(&req, Arc::new(NoHostOps)).unwrap().output;
    assert_eq!(stub["dry_run"], true);
    assert_eq!(stub["stdout_cap_truncated"], false);
    assert_eq!(stub["stderr_cap_truncated"], false);
    toolreg::validate_against(&validator, &stub).unwrap();

    let no_dry_run_validator = toolreg::compile_schema(&strict_schema(true, false)).unwrap();
    assert!(toolreg::validate_against(&no_dry_run_validator, &stub)
        .unwrap_err()
        .contains("dry_run"));
}
