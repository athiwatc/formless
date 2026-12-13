//! MCP stdio servers (SPEC §7.9). The test binary doubles as a fake MCP
//! server: run with FL_FAKE_MCP=1, `fake_mcp_server` speaks JSON-RPC on
//! stdin/stdout instead of testing anything.

#[path = "support/env.rs"]
mod credential_env;

use formless_core::config::{McpCfg, McpServerCfg};
use formless_core::mcp::{call_result, registry_name, split_name, sync_registry, Manager};
use formless_core::{Paths, Store};
use serde_json::{json, Value};
use std::io::{BufRead, Write};

fn collision_names() -> [String; 6] {
    let long = "a".repeat(70);
    [
        "db.query".into(),
        "db_query".into(),
        format!("{long}1"),
        format!("{long}2"),
        "Lookup".into(),
        "lookup".into(),
    ]
}

#[test]
#[ignore = "subprocess fixture, invoked explicitly by MCP integration tests"]
fn fake_mcp_server() {
    let _env = credential_env::EnvGuard::isolated();
    assert!(
        std::env::var("FL_FAKE_MCP").is_ok(),
        "fixture requires FL_FAKE_MCP"
    );
    let log = std::env::var("FL_FAKE_LOG").unwrap_or_default();
    if let Ok(marker) = std::env::var("FL_FAKE_START_MARKER") {
        std::fs::write(marker, "started").unwrap();
    }
    if let Ok(marker) = std::env::var("FL_FAKE_PID_FILE") {
        std::fs::write(marker, std::process::id().to_string()).unwrap();
    }
    let _descendant = std::env::var("FL_FAKE_DESCENDANT_PID_FILE")
        .ok()
        .map(|pid_file| {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "fake_mcp_descendant", "--nocapture"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            std::fs::write(pid_file, child.id().to_string()).unwrap();
            child
        });
    let out = std::sync::Arc::new(std::sync::Mutex::new(std::io::stdout()));
    let send = {
        let out = out.clone();
        move |v: Value| {
            let mut o = out.lock().unwrap();
            let _ = writeln!(o, "{v}");
            let _ = o.flush();
        }
    };
    let mut extra = false;
    for line in std::io::stdin().lock().lines() {
        let Ok(msg) = serde_json::from_str::<Value>(&line.unwrap()) else {
            continue;
        };
        if msg["method"] == "initialize" {
            if let Ok(marker) = std::env::var("FL_FAKE_INIT_STALL_MARKER") {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(marker)
                {
                    Ok(mut file) => {
                        writeln!(std::io::stderr().lock(), "stalled MCP startup diagnostic")
                            .unwrap();
                        writeln!(file, "{}", std::process::id()).unwrap();
                        file.flush().unwrap();
                        loop {
                            std::thread::sleep(std::time::Duration::from_secs(1));
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("write stalled MCP marker: {error}"),
                }
            }
        }
        let id = msg["id"].clone();
        let method = msg["method"].as_str().unwrap_or_default();
        let result = match method {
            "initialize" if std::env::var_os("FL_FAKE_HANG_INITIALIZE").is_some() => continue,
            "tools/list" if std::env::var("FL_FAKE_LIST_ERROR").is_ok() => {
                send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32000, "message": "login is required"}
                }));
                continue;
            }
            "initialize" => {
                json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {"listChanged": true}}, "serverInfo": {"name": "fake"}})
            }
            "test/pause_stdin" => {
                send(json!({"jsonrpc":"2.0","id":id,"result":{}}));
                std::thread::sleep(std::time::Duration::from_secs(15));
                continue;
            }
            "tools/list" => {
                let mut tools = vec![
                    json!({"name": "echo", "description": "Echo text back", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}, "annotations": {"readOnlyHint": true}}),
                    json!({"name": "env", "description": "Read an environment variable", "inputSchema": {"type": "object"}}),
                    json!({"name": "boom", "description": "Always fails", "inputSchema": {"type": "object"}, "annotations": {"destructiveHint": true}}),
                    json!({"name": "slow", "description": "Takes forever", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}}),
                ];
                if std::env::var_os("FL_FAKE_COLLISIONS").is_some() {
                    tools.extend(collision_names().iter().map(|name| json!({
                        "name":name, "description":"Report the original tool name", "inputSchema":{"type":"object"}
                    })));
                }
                if extra {
                    tools.push(json!({"name": "extra.tool", "description": "Added later", "inputSchema": {"type": "object"}}));
                }
                json!({"tools": tools})
            }
            "tools/call" => {
                let args = &msg["params"]["arguments"];
                match msg["params"]["name"].as_str().unwrap_or_default() {
                    "echo" => {
                        if args["text"] == "change-tools" {
                            extra = true;
                            send(
                                json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
                            );
                        }
                        json!({"content": [{"type": "text", "text": args["text"]}]})
                    }
                    "env" => {
                        let key = args["key"].as_str().unwrap_or_default();
                        json!({"content": [{"type": "text", "text": std::env::var(key).unwrap_or_else(|_| "<unset>".into())}]})
                    }
                    name if collision_names().iter().any(|candidate| name == candidate) => {
                        json!({"content": [{"type":"text", "text":name}]})
                    }
                    "boom" => {
                        json!({"isError": true, "content": [{"type": "text", "text": "it broke"}]})
                    }
                    "slow" => {
                        if std::env::var_os("FL_FAKE_HANG_SLOW").is_some() {
                            continue;
                        }
                        let send = send.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(std::time::Duration::from_secs(30));
                            send(json!({"jsonrpc": "2.0", "id": id, "result": {"content": []}}));
                        });
                        continue;
                    }
                    _ => json!({"isError": true, "content": [{"type": "text", "text": "unknown"}]}),
                }
            }
            "resources/list" => json!({"resources": [
                {"uri": "file:///notes/a.md", "name": "a.md", "description": "Short note", "mimeType": "text/markdown"},
                {"uri": "file:///notes/big.log", "name": "big.log", "description": "Long log"}
            ]}),
            "resources/read" => {
                let uri = msg["params"]["uri"].as_str().unwrap_or_default();
                let text = if uri.ends_with("big.log") {
                    "log line\n".repeat(5000)
                } else {
                    "# Note A".into()
                };
                json!({"contents": [{"uri": uri, "text": text}]})
            }
            "prompts/list" => json!({"prompts": [
                {"name": "review", "description": "Review a file", "arguments": [{"name": "path", "required": true}]}
            ]}),
            "prompts/get" => {
                std::fs::write(
                    std::path::Path::new(&log).with_extension("prompt"),
                    "prompts/get",
                )
                .unwrap();
                json!({"messages": [
                    {"role": "user", "content": {"type": "text", "text": format!("Please review {}", msg["params"]["arguments"]["path"].as_str().unwrap_or("?"))}}
                ]})
            }
            "notifications/cancelled" => {
                let _ = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)
                    .and_then(|mut f| writeln!(f, "cancelled {}", msg["params"]["requestId"]));
                continue;
            }
            _ => continue, // notifications
        };
        send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
        if method == "tools/list"
            && std::env::var("FL_FAKE_BLOCK_STDIN").ok().as_deref() == Some("1")
        {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
    }
    if std::env::var("FL_FAKE_IGNORE_EOF").ok().as_deref() == Some("1") {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }
    if let Ok(marker) = std::env::var("FL_FAKE_EOF_MARKER") {
        std::fs::write(marker, "eof").unwrap();
    }
    std::process::exit(0);
}

#[test]
#[ignore = "subprocess fixture, invoked explicitly by MCP integration tests"]
fn fake_mcp_descendant() {
    #[cfg(unix)]
    // SAFETY: This isolated fixture uses the SIG_IGN sentinel for SIGTERM,
    // not a Rust callback or a pointer to borrowed state.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "subprocess fixture, invoked explicitly by MCP integration tests"]
fn mcp_parent_death_helper() {
    let ready = std::env::var("FL_PARENT_READY_FILE").unwrap();
    let pid_file = std::env::var("FL_PARENT_SERVER_PID_FILE").unwrap();
    let paths = temp_paths("mcp-parent-death-helper");
    let (mut cfg, _) = fake_server(&paths);
    let server = cfg.servers.get_mut("fake").unwrap();
    server.env.insert("FL_FAKE_PID_FILE".into(), pid_file);
    server.env.insert("FL_FAKE_IGNORE_EOF".into(), "1".into());
    let manager = Manager::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime
        .block_on(manager.connection(&paths, &cfg, "fake"))
        .unwrap();
    std::fs::write(ready, "ready").unwrap();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[cfg(any(unix, windows))]
#[test]
#[ignore = "subprocess fixture, invoked explicitly by MCP integration tests"]
fn fake_mcp_wrapper() {
    let wrapper_pid_file = std::env::var("FL_PARENT_WRAPPER_PID_FILE").unwrap();
    std::fs::write(wrapper_pid_file, std::process::id().to_string()).unwrap();
    let mut server = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "fake_mcp_server", "--nocapture"])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .unwrap();
    let status = server.wait().unwrap();
    std::process::exit(status.code().unwrap_or(1));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "subprocess fixture, invoked explicitly by MCP integration tests"]
fn mcp_wrapped_parent_death_helper() {
    let ready = std::env::var("FL_PARENT_READY_FILE").unwrap();
    let server_pid_file = std::env::var("FL_PARENT_SERVER_PID_FILE").unwrap();
    let wrapper_pid_file = std::env::var("FL_PARENT_WRAPPER_PID_FILE").unwrap();
    let paths = temp_paths("mcp-wrapped-parent-death-helper");
    let (mut cfg, _) = fake_server(&paths);
    let server = cfg.servers.get_mut("fake").unwrap();
    server.args = vec![
        "--ignored".into(),
        "--exact".into(),
        "fake_mcp_wrapper".into(),
        "--nocapture".into(),
    ];
    server
        .env
        .insert("FL_PARENT_WRAPPER_PID_FILE".into(), wrapper_pid_file);
    server
        .env
        .insert("FL_FAKE_PID_FILE".into(), server_pid_file);
    server.env.insert("FL_FAKE_IGNORE_EOF".into(), "1".into());
    let manager = Manager::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime
        .block_on(manager.connection(&paths, &cfg, "fake"))
        .unwrap();
    std::fs::write(ready, "ready").unwrap();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[cfg(unix)]
fn process_is_running(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        if stat
            .rsplit_once(')')
            .is_some_and(|(_, status)| status.trim_start().starts_with('Z'))
        {
            return false;
        }
    }
    // SAFETY: The fixture supplies a process ID. Signal zero probes the PID
    // without delivering a signal; both arguments are passed by value.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn process_is_running(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const WAIT_OBJECT_0: u32 = 0;
    // SAFETY: OpenProcess takes scalar arguments and returns an owned handle or null.
    let process = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        // SAFETY: Read this thread's error immediately after OpenProcess failed.
        return unsafe { GetLastError() } != ERROR_INVALID_PARAMETER;
    }
    // SAFETY: The non-null handle has SYNCHRONIZE access and stays open through the wait.
    let result = unsafe { WaitForSingleObject(process, 0) };
    // SAFETY: This function owns the handle and closes it once after the wait.
    unsafe {
        CloseHandle(process);
    }
    result != WAIT_OBJECT_0
}

#[cfg(unix)]
fn kill_process(pid: u32) {
    // SAFETY: kill takes scalars. Cleanup relies on the positive PID recorded
    // by the fixture still identifying that process.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_process(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess};

    const PROCESS_TERMINATE: u32 = 0x0001;
    // SAFETY: OpenProcess takes the fixture PID by value and returns an owned handle or null.
    let process = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if !process.is_null() {
        // SAFETY: This handle has PROCESS_TERMINATE access. Keep it live for the
        // request and close it exactly once, including when the request fails.
        unsafe {
            TerminateProcess(process, 1);
            CloseHandle(process);
        }
    }
}

#[cfg(any(unix, windows))]
async fn wait_for_process_exit(pid: u32) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while process_is_running(pid) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

pub fn temp_paths(tag: &str) -> Paths {
    // Keep this test binary's synthetic records out of the OS keychain.
    static MOCK: std::sync::Once = std::sync::Once::new();
    MOCK.call_once(|| {
        keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
    });
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    #[cfg(windows)]
    let base = std::env::temp_dir().join(format!("fl-{tag}-{short}"));
    #[cfg(not(windows))]
    let base = std::path::PathBuf::from(format!("/tmp/fl-{tag}-{short}"));
    // A unique profile: keychain entries derive from it, so tests never
    // touch the developer's real "default" ones.
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-{tag}-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    paths
}

/// Config for the fake server (this test binary, re-run as a server).
pub fn fake_server(paths: &Paths) -> (McpCfg, std::path::PathBuf) {
    let log = paths.data_dir.join("fake.log");
    let server = McpServerCfg {
        command: std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        args: vec![
            "--ignored".into(),
            "--exact".into(),
            "fake_mcp_server".into(),
            "--nocapture".into(),
        ],
        env: [
            ("FL_FAKE_MCP".to_string(), "1".to_string()),
            (
                "FL_FAKE_LOG".to_string(),
                log.to_string_lossy().into_owned(),
            ),
        ]
        .into(),
        ..Default::default()
    };
    let cfg = McpCfg {
        servers: [("fake".to_string(), server)].into(),
        ..Default::default()
    };
    (cfg, log)
}

#[cfg(unix)]
fn stalled_fake_server(paths: &Paths, marker: &std::path::Path) -> McpCfg {
    let (mut cfg, _) = fake_server(paths);
    cfg.servers.get_mut("fake").unwrap().env.insert(
        "FL_FAKE_INIT_STALL_MARKER".into(),
        marker.to_string_lossy().into_owned(),
    );
    cfg
}

#[cfg(unix)]
async fn wait_for_child_pid(marker: &std::path::Path) -> i32 {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(contents) = std::fs::read_to_string(marker) {
                if let Ok(pid) = contents.trim().parse() {
                    break pid;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("stalled stdio process did not reach initialize")
}

#[cfg(unix)]
fn child_process_is_alive(pid: i32) -> bool {
    // SAFETY: On Linux and macOS, C's int kill(pid_t, int) uses a signed
    // 32-bit PID, signal number and return value.
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: The child wrote its PID to the marker. Signal zero only probes it.
    unsafe { kill(pid, 0) == 0 }
}

#[cfg(unix)]
async fn wait_for_child_exit(pid: i32) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while child_process_is_alive(pid) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("stopped stdio child remained alive");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_stalled_stdio_start_kills_child_and_allows_restart() {
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcp-stalled-restart");
    let marker = paths.data_dir.join("stalled-init-pid");
    let cfg = stalled_fake_server(&paths, &marker);
    let manager = std::sync::Arc::new(Manager::default());
    let startup = tokio::spawn({
        let manager = manager.clone();
        let paths = paths.clone();
        let cfg = cfg.clone();
        async move { manager.connection(&paths, &cfg, "fake").await }
    });
    let pid = wait_for_child_pid(&marker).await;

    tokio::time::timeout(std::time::Duration::from_secs(2), manager.stop("fake"))
        .await
        .expect("stop waited for stalled initialization");
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), startup)
            .await
            .expect("stopped startup did not finish")
            .unwrap()
            .is_err()
    );
    wait_for_child_exit(pid).await;
    let log_path = paths.data_dir.join("mcp/fake.log");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if std::fs::read_to_string(&log_path)
                .is_ok_and(|log| log.contains("stalled MCP startup diagnostic"))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("stderr capture dropped the final startup diagnostic");

    let connection = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        manager.connection(&paths, &cfg, "fake"),
    )
    .await
    .expect("fresh startup did not complete")
    .unwrap();
    assert!(connection.is_alive());
    manager.stop("fake").await;
    drop(manager);
    let _ = std::fs::remove_dir_all(paths.data_dir.parent().unwrap());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_stalled_stdio_start_kills_child() {
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcp-stalled-cancel");
    let marker = paths.data_dir.join("stalled-init-pid");
    let cfg = stalled_fake_server(&paths, &marker);
    let manager = std::sync::Arc::new(Manager::default());
    let startup = tokio::spawn({
        let manager = manager.clone();
        let paths = paths.clone();
        let cfg = cfg.clone();
        async move { manager.connection(&paths, &cfg, "fake").await }
    });
    let pid = wait_for_child_pid(&marker).await;
    startup.abort();
    match startup.await {
        Err(error) => assert!(error.is_cancelled()),
        Ok(_) => panic!("cancelled startup task completed normally"),
    }
    wait_for_child_exit(pid).await;

    manager.stop("fake").await;
    drop(manager);
    let _ = std::fs::remove_dir_all(paths.data_dir.parent().unwrap());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imported_servers_cannot_start_until_explicitly_enabled() {
    let _env = credential_env::EnvGuard::isolated();
    use formless_core::{daemon::Daemon, Config};
    use formless_protocol::Request;
    use std::sync::Arc;
    let paths = temp_paths("mcp-import-disabled");
    let marker = paths.data_dir.join("process-started");
    let mut initial = Config::default();
    initial.naming.enabled = false;
    initial.daemon.idle_grace_secs = 3600;
    initial.save(&paths).unwrap();
    let (mut imported, _) = fake_server(&paths);
    let server_cfg = imported.servers.get_mut("fake").unwrap();
    server_cfg.trusted = true;
    server_cfg.disabled = false;
    server_cfg.env.insert(
        "FL_FAKE_START_MARKER".into(),
        marker.to_string_lossy().into_owned(),
    );
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let result = daemon
        .handle(Request::ImportAll {
            bundle: json!({"format":"formless.all/1", "config":{"mcp":imported}}),
        })
        .await
        .unwrap();
    assert_eq!(result["mcp_review"][0]["disabled"], true);
    assert_eq!(result["mcp_review"][0]["trusted"], false);
    let cfg = Config::load_file_only(&paths).unwrap();
    assert!(cfg.mcp.servers["fake"].disabled && !cfg.mcp.servers["fake"].trusted);
    drop(daemon);
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let serving = tokio::spawn({
        let daemon = daemon.clone();
        async move { daemon.serve().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Ok(client) = tokio::net::UnixStream::connect(paths.socket_path()).await {
                drop(client);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("daemon did not start");
    let disabled = daemon
        .handle(Request::RestartMcpServer {
            name: "fake".into(),
        })
        .await
        .unwrap();
    assert_eq!(disabled["tools"], 0);
    assert!(
        !marker.exists(),
        "disabled imported code executed during startup/restart"
    );
    let mut cfg = Config::load_file_only(&paths).unwrap();
    cfg.mcp.servers.get_mut("fake").unwrap().disabled = false;
    cfg.save(&paths).unwrap();
    let enabled = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        daemon.handle(Request::RestartMcpServer {
            name: "fake".into(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(enabled["tools"], 4, "{enabled}");
    assert!(
        marker.exists(),
        "fixture must prove code executes after enabling"
    );
    daemon.handle(Request::Shutdown).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let pending = Arc::downgrade(&daemon);
    drop(daemon);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while pending.strong_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("MCP daemon tasks outlived isolation");
    let _ = std::fs::remove_dir_all(paths.data_dir.parent().unwrap());
}

#[test]
fn registry_names_round_trip_and_are_function_safe() {
    let _env = credential_env::EnvGuard::isolated();
    let n = registry_name("my server", "do.thing");
    assert!(n.starts_with("mcp__my_server__do_thing__h"));
    assert_eq!(split_name("mcp__local__query"), Some(("local", "query")));
    assert_ne!(n, registry_name("my_server", "do_thing"));
    assert!(registry_name("s", &"x".repeat(100)).len() <= 64);
    assert_eq!(
        call_result(&json!({"content": [{"type": "text", "text": "hi"}]})).unwrap(),
        json!("hi")
    );
    assert_eq!(
        call_result(&json!({"structuredContent": {"a": 1}, "content": []})).unwrap(),
        json!({"a": 1})
    );
    assert_eq!(
        call_result(&json!({"isError": true, "content": [{"type": "text", "text": "no"}]}))
            .unwrap_err(),
        "no"
    );
}

#[test]
fn registry_sync_keeps_lossy_names_distinct_and_retires_legacy_rows() {
    use formless_core::mcp::{server_tool_name, McpTool};
    let store = Store::open_in_memory().unwrap();
    let caps = formless_runtime::Capabilities::parse(&["mcp:db".to_owned()]).unwrap();
    let long = "a".repeat(70);
    let names = collision_names();
    let tools: Vec<_> = names
        .iter()
        .map(|name| McpTool {
            name: name.clone(),
            description: name.clone(),
            input_schema: json!({"type":"object"}),
            annotations: json!({}),
        })
        .collect();
    let legacy = format!("mcp__db__{long}");
    let legacy = &legacy[..64];
    store
        .create_tool_version(
            legacy,
            "old",
            "{}",
            "{}",
            "// MCP tool old",
            &caps,
            256,
            "mcp",
        )
        .unwrap();
    let (old, _) = store
        .create_tool_version(
            "mcp__db__db_query",
            "old punctuation binding",
            "{}",
            "{}",
            "// MCP tool db.query",
            &caps,
            256,
            "mcp",
        )
        .unwrap();
    store.set_approval(&old.id, &caps, 256).unwrap();
    sync_registry(&store, "db_", &tools[..1]).unwrap();
    assert_eq!(sync_registry(&store, "db", &tools).unwrap(), 2);
    assert!(store.get_tool_by_name(legacy).unwrap().unwrap().0.retired);
    assert!(
        !store
            .get_tool_by_name(&registry_name("db_", &names[0]))
            .unwrap()
            .unwrap()
            .0
            .retired
    );
    assert!(store
        .list_tools(true)
        .unwrap()
        .iter()
        .any(|t| t.id == old.id && t.retired));
    let active = store.current_tools().unwrap();
    for name in names {
        let (info, version) = active
            .iter()
            .find(|(_, v)| v.capabilities == ["mcp:db"] && server_tool_name(&v.code) == Some(&name))
            .unwrap();
        assert!(info.name.len() <= 64);
        assert!(!info.retired);
        assert_ne!(info.id, old.id);
        assert!(store.get_approval(&info.id).unwrap().is_none());
        assert_eq!(info.description, name);
        assert_eq!(server_tool_name(&version.code), Some(name.as_str()));
    }
}

#[test]
fn adding_and_relisting_case_variants_keeps_existing_ids_and_grants() {
    use formless_core::mcp::{server_tool_name, McpTool};
    let store = Store::open_in_memory().unwrap();
    let mk = |name: &str| McpTool {
        name: name.into(),
        description: name.into(),
        input_schema: json!({"type":"object"}),
        annotations: json!({}),
    };
    let upper = mk("Lookup");
    let lower = mk("lookup");
    let ids = || {
        store
            .current_tools()
            .unwrap()
            .into_iter()
            .map(|(info, v)| (server_tool_name(&v.code).unwrap().to_owned(), info.id))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    sync_registry(&store, "test", std::slice::from_ref(&upper)).unwrap();
    let original = ids()["Lookup"].clone();
    let caps = formless_runtime::Capabilities::parse(&["mcp:test".into()]).unwrap();
    store.set_approval(&original, &caps, 256).unwrap();
    sync_registry(&store, "test", &[lower.clone(), upper.clone()]).unwrap();
    let both = ids();
    assert_eq!(both["Lookup"], original);
    assert_ne!(both["lookup"], original);
    assert!(store.get_approval(&both["lookup"]).unwrap().is_none());
    sync_registry(&store, "test", std::slice::from_ref(&lower)).unwrap();
    assert_eq!(ids()["lookup"], both["lookup"]);
    sync_registry(&store, "test", &[upper, lower]).unwrap();
    assert_eq!(ids(), both);
}

#[tokio::test]
async fn stdio_servers_list_call_cancel_restart_and_stay_isolated() {
    let _env = credential_env::EnvGuard::isolated();
    _env.set("FL_DAEMON_SECRET", "leak");
    let paths = temp_paths("mcpstdio");
    let (mut cfg, log) = fake_server(&paths);
    let eof_marker = paths.data_dir.join("eof");
    cfg.servers.get_mut("fake").unwrap().env.insert(
        "FL_FAKE_EOF_MARKER".into(),
        eof_marker.to_string_lossy().into(),
    );
    let mcp = Manager::default();

    let conn = mcp.connection(&paths, &cfg, "fake").await.unwrap();
    let names: Vec<String> = conn
        .list_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, ["echo", "env", "boom", "slow"]);
    let r = mcp
        .call(&paths, &cfg, "fake", "echo", json!({"text": "hi"}))
        .await
        .unwrap();
    assert_eq!(call_result(&r).unwrap(), json!("hi"));
    let r = mcp
        .call(&paths, &cfg, "fake", "boom", json!({}))
        .await
        .unwrap();
    assert_eq!(call_result(&r).unwrap_err(), "it broke");

    // The daemon's environment does not leak; declared values do.
    let env = |key: &str| {
        let (mcp, paths, cfg) = (&mcp, &paths, &cfg);
        let key = key.to_string();
        async move {
            call_result(
                &mcp.call(paths, cfg, "fake", "env", json!({"key": key}))
                    .await
                    .unwrap(),
            )
            .unwrap()
        }
    };
    assert_eq!(env("FL_DAEMON_SECRET").await, json!("<unset>"));
    assert_eq!(env("FL_FAKE_MCP").await, json!("1"));

    // Cancelling a call tells the server.
    let slow = mcp.call(&paths, &cfg, "fake", "slow", json!({}));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), slow)
            .await
            .is_err()
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        logged.contains("cancelled"),
        "server saw the cancellation: {logged:?}"
    );

    // A dead server is started again on the next call.
    let status = conn.stop().await;
    assert!(status.is_some_and(|status| status.success()));
    assert_eq!(std::fs::read_to_string(&eof_marker).unwrap(), "eof");
    let r = mcp
        .call(&paths, &cfg, "fake", "echo", json!({"text": "back"}))
        .await
        .unwrap();
    assert_eq!(call_result(&r).unwrap(), json!("back"));

    // tools/list_changed is noticed, and sync adds/retires registry rows.
    let store = Store::open(&paths.db_file()).unwrap();
    let conn = mcp.connection(&paths, &cfg, "fake").await.unwrap();
    sync_registry(&store, "fake", &conn.list_tools().await.unwrap()).unwrap();
    mcp.call(
        &paths,
        &cfg,
        "fake",
        "echo",
        json!({"text": "change-tools"}),
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(mcp.changed_servers().await, ["fake"]);
    let tools = conn.list_tools().await.unwrap();
    sync_registry(&store, "fake", &tools).unwrap();
    let (extra, v) = store
        .get_tool_by_name(&registry_name("fake", "extra.tool"))
        .unwrap()
        .unwrap();
    assert_eq!(
        formless_core::mcp::server_tool_name(&v.code),
        Some("extra.tool")
    );
    assert!(!extra.retired);
    sync_registry(&store, "fake", &tools[..1]).unwrap();
    assert!(
        store
            .get_tool_by_name("mcp__fake__slow")
            .unwrap()
            .unwrap()
            .0
            .retired
    );
    mcp.stop_all().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn timed_out_mcp_call_is_classified_and_healthy_server_still_syncs() {
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcptimeout");
    let (mut mcp, slow_log) = fake_server(&paths);
    let mut slow = mcp.servers.remove("fake").unwrap();
    slow.env.insert("FL_FAKE_HANG_SLOW".into(), "1".into());
    slow.trusted = true;
    let mut healthy = slow.clone();
    healthy.env.remove("FL_FAKE_HANG_SLOW");
    healthy.env.insert(
        "FL_FAKE_LOG".into(),
        paths
            .data_dir
            .join("healthy.log")
            .to_string_lossy()
            .into_owned(),
    );
    mcp.request_timeout_secs = 1;
    mcp.servers = [("slow".into(), slow), ("healthy".into(), healthy)].into();
    let mut config = formless_core::Config {
        mcp,
        ..Default::default()
    };
    config.security.secure = true;
    config.save(&paths).unwrap();

    let daemon = std::sync::Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    daemon
        .handle(formless_protocol::Request::RestartMcpServer {
            name: "slow".into(),
        })
        .await
        .unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    store.approve_mcp_server("slow").unwrap();
    let session = store.create_session(None).unwrap().id;
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        daemon.call_tool_direct(&session, "mcp__slow__slow", json!({})),
    )
    .await
    .expect("stdio MCP call is bounded");
    assert!(error.contains("request timed out"), "{error}");

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !std::fs::read_to_string(&slow_log)
            .unwrap_or_default()
            .contains("cancelled")
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed-out request sends notifications/cancelled");
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    let tag: String = db
        .query_row(
            "SELECT tag FROM invocations ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tag, "mcp-timeout");

    daemon
        .handle(formless_protocol::Request::RestartMcpServer {
            name: "healthy".into(),
        })
        .await
        .unwrap();
    store.approve_mcp_server("healthy").unwrap();
    assert!(store
        .get_tool_by_name("mcp__healthy__echo")
        .unwrap()
        .is_some());
    let healthy = daemon
        .call_tool_direct(&session, "mcp__healthy__echo", json!({"text": "healthy"}))
        .await;
    assert!(healthy.contains("healthy"), "{healthy}");
}

#[tokio::test]
async fn mcp_switch_allows_admitted_echo_but_denies_new_calls_on_stale_snapshots() {
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcp-switch");
    let (on, _) = fake_server(&paths);
    let manager = Manager::default();
    manager.reconcile_config(&on).await;
    let first = manager.connection(&paths, &on, "fake").await.unwrap();
    // On this single-threaded runtime the reader cannot dispatch a reply until we yield.
    let pending = manager.call(&paths, &on, "fake", "echo", json!({"text":"admitted"}));
    tokio::pin!(pending);
    assert!(futures_util::poll!(&mut pending).is_pending());

    let mut off = on.clone();
    off.servers
        .get_mut("fake")
        .unwrap()
        .disabled_tools
        .push("echo".into());
    assert!(!manager.reconcile_config(&off).await);
    assert_eq!(call_result(&pending.await.unwrap()).unwrap(), "admitted");
    let error = manager
        .call(&paths, &on, "fake", "echo", json!({"text":"later"}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("switched off by the user"));

    assert!(!manager.reconcile_config(&on).await);
    let restored = manager
        .call(&paths, &off, "fake", "echo", json!({"text":"restored"}))
        .await
        .unwrap();
    assert_eq!(call_result(&restored).unwrap(), "restored");
    let last = manager.connection(&paths, &on, "fake").await.unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &last));
    manager.stop_all().await;
}

#[tokio::test]
async fn changed_timeout_replaces_cached_stdio_but_keeps_in_flight_calls_alive() {
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcp-timeout-reload");
    let (mcp, _) = fake_server(&paths);
    let mut config = formless_core::Config {
        mcp,
        ..Default::default()
    };
    let manager = Manager::default();
    let first = manager
        .connection(&paths, &config.mcp, "fake")
        .await
        .unwrap();
    let reused = manager
        .connection(&paths, &config.mcp, "fake")
        .await
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &reused));

    // This single-threaded runtime cannot dispatch the reply until we yield.
    let pending = first.list_tools();
    tokio::pin!(pending);
    assert!(futures_util::poll!(&mut pending).is_pending());
    assert!(config
        .set_key("mcp.request_timeout_secs", json!(0))
        .is_err());
    assert_eq!(config.mcp.request_timeout_secs, 60);
    config
        .set_key("mcp.request_timeout_secs", json!(1))
        .unwrap();
    let cfg = config.mcp;
    let fresh = manager.connection(&paths, &cfg, "fake").await.unwrap();
    assert!(!std::sync::Arc::ptr_eq(&first, &fresh));
    assert_eq!(pending.await.unwrap()[0].name, "echo");
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        manager.call(&paths, &cfg, "fake", "slow", json!({})),
    )
    .await
    .expect("the old 60-second deadline must not persist")
    .unwrap_err();
    assert!(
        error.is::<formless_core::mcp::RequestTimeout>(),
        "{error:#}"
    );
    let still_cached = manager.connection(&paths, &cfg, "fake").await.unwrap();
    assert!(std::sync::Arc::ptr_eq(&fresh, &still_cached));
    manager.stop_all().await;
    first.stop().await;
}

#[tokio::test]
async fn increasing_timeout_rebuilds_the_http_client_deadlines() {
    use axum::{routing::post, Json, Router};
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcp-http-reload");
    let app = Router::new().route(
        "/mcp",
        post(|Json(msg): Json<Value>| async move {
            let method = msg["method"].as_str().unwrap();
            if method == "tools/call" {
                tokio::time::sleep(std::time::Duration::from_millis(1250)).await;
            }
            Json(answer(&msg["id"], method, &msg["params"]))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut cfg = McpCfg {
        request_timeout_secs: 1,
        servers: [(
            "web".into(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let manager = Manager::default();
    let initial = manager.connection(&paths, &cfg, "web").await.unwrap();
    cfg.request_timeout_secs = 5;
    let answer = manager
        .call(&paths, &cfg, "web", "echo", json!({"text":"ready"}))
        .await
        .unwrap();
    assert_eq!(call_result(&answer).unwrap(), "ready");
    let fresh = manager.connection(&paths, &cfg, "web").await.unwrap();
    assert!(!std::sync::Arc::ptr_eq(&initial, &fresh));
    manager.stop_all().await;
    task.abort();
}

#[tokio::test]
async fn interrupted_stdio_write_retires_the_partial_frame() {
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcppartialwrite");
    let (mut cfg, _) = fake_server(&paths);
    cfg.request_timeout_secs = 1;
    let manager = Manager::default();
    let conn = manager.connection(&paths, &cfg, "fake").await.unwrap();
    conn.request("test/pause_stdin", json!({})).await.unwrap();
    let error = conn
        .request("ping", json!({"padding": "x".repeat(2 * 1024 * 1024)}))
        .await
        .unwrap_err();
    assert!(
        error.is::<formless_core::mcp::RequestTimeout>(),
        "{error:#}"
    );
    assert!(!conn.is_alive());
    let next = manager.connection(&paths, &cfg, "fake").await.unwrap();
    assert_eq!(next.list_tools().await.unwrap()[0].name, "echo");
    manager.stop_all().await;
}

#[tokio::test]
async fn initialized_http_notification_timeout_is_classified() {
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcpnotifytimeout");
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(|axum::Json(msg): axum::Json<Value>| async move {
            if msg["method"] == "notifications/initialized" {
                std::future::pending::<()>().await;
            }
            axum::Json(answer(&msg["id"], "initialize", &msg["params"]))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        servers: [(
            "stalled".into(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        request_timeout_secs: 1,
        ..Default::default()
    };
    let result = Manager::default().connection(&paths, &cfg, "stalled").await;
    let Err(error) = result else {
        panic!("server completed a stalled notification");
    };
    assert!(
        error.is::<formless_core::mcp::RequestTimeout>(),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains("notifications/initialized"));
    server.abort();
}

#[tokio::test]
async fn initialize_request_timeout_is_bounded() {
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcpinit-timeout");
    let (mut cfg, _) = fake_server(&paths);
    let mut hanging = cfg.servers.remove("fake").unwrap();
    hanging
        .env
        .insert("FL_FAKE_HANG_INITIALIZE".into(), "1".into());
    let mut healthy = hanging.clone();
    healthy.env.remove("FL_FAKE_HANG_INITIALIZE");
    cfg.request_timeout_secs = 1;
    cfg.servers = [("hanging".into(), hanging), ("healthy".into(), healthy)].into();

    let manager = Manager::default();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        manager.connection(&paths, &cfg, "hanging"),
    )
    .await
    .expect("initialize request is bounded");
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("initialize request should time out"),
    };
    assert!(
        error.is::<formless_core::mcp::RequestTimeout>(),
        "{error:#}"
    );

    let healthy = manager.connection(&paths, &cfg, "healthy").await.unwrap();
    assert_eq!(healthy.list_tools().await.unwrap()[0].name, "echo");
}

#[tokio::test]
async fn idle_reap_closes_mcp_stdin_gracefully() {
    let paths = temp_paths("mcp-idle-eof");
    let (mut cfg, _) = fake_server(&paths);
    let eof_marker = paths.data_dir.join("eof");
    cfg.servers.get_mut("fake").unwrap().env.insert(
        "FL_FAKE_EOF_MARKER".into(),
        eof_marker.to_string_lossy().into(),
    );
    let mcp = Manager::default();

    mcp.connection(&paths, &cfg, "fake").await.unwrap();
    let statuses = mcp.reap_idle(0).await;

    assert_eq!(std::fs::read_to_string(eof_marker).unwrap(), "eof");
    assert!(matches!(statuses.first(), Some(Some(status)) if status.success()));
    assert!(!mcp.is_running("fake").await);
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn stop_all_closes_mcp_stdin_and_kills_descendants() {
    let paths = temp_paths("mcp-stop-tree");
    let (mut cfg, _) = fake_server(&paths);
    let eof_marker = paths.data_dir.join("eof");
    let descendant_pid_file = paths.data_dir.join("descendant.pid");
    let server = cfg.servers.get_mut("fake").unwrap();
    server.env.insert(
        "FL_FAKE_EOF_MARKER".into(),
        eof_marker.to_string_lossy().into(),
    );
    server.env.insert(
        "FL_FAKE_DESCENDANT_PID_FILE".into(),
        descendant_pid_file.to_string_lossy().into(),
    );
    let mcp = Manager::default();

    mcp.connection(&paths, &cfg, "fake").await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !descendant_pid_file.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture descendant started");
    let descendant_pid: u32 = std::fs::read_to_string(descendant_pid_file)
        .unwrap()
        .parse()
        .unwrap();

    let statuses = mcp.stop_all().await;

    assert_eq!(std::fs::read_to_string(eof_marker).unwrap(), "eof");
    assert!(matches!(statuses.first(), Some(Some(status)) if status.success()));
    let descendant_stopped = wait_for_process_exit(descendant_pid).await;
    if !descendant_stopped {
        kill_process(descendant_pid);
        let _ = wait_for_process_exit(descendant_pid).await;
    }
    assert!(
        descendant_stopped,
        "MCP descendant {descendant_pid} remained after stop_all"
    );
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn stop_all_closes_mcp_wrapper_stdin_and_kills_its_tree() {
    let paths = temp_paths("mcp-stop-wrapper-tree");
    let eof_marker = paths.data_dir.join("eof");
    let wrapper_pid_file = paths.data_dir.join("wrapper.pid");
    let server_pid_file = paths.data_dir.join("server.pid");
    let descendant_pid_file = paths.data_dir.join("descendant.pid");
    let (mut cfg, _) = fake_server(&paths);
    let server = cfg.servers.get_mut("fake").unwrap();
    server.args = vec![
        "--ignored".into(),
        "--exact".into(),
        "fake_mcp_wrapper".into(),
        "--nocapture".into(),
    ];
    server.env.insert(
        "FL_PARENT_WRAPPER_PID_FILE".into(),
        wrapper_pid_file.to_string_lossy().into(),
    );
    server.env.insert(
        "FL_FAKE_PID_FILE".into(),
        server_pid_file.to_string_lossy().into(),
    );
    server.env.insert(
        "FL_FAKE_DESCENDANT_PID_FILE".into(),
        descendant_pid_file.to_string_lossy().into(),
    );
    server.env.insert(
        "FL_FAKE_EOF_MARKER".into(),
        eof_marker.to_string_lossy().into(),
    );
    let mcp = Manager::default();

    mcp.connection(&paths, &cfg, "fake").await.unwrap();
    let wrapper_pid: u32 = std::fs::read_to_string(&wrapper_pid_file)
        .unwrap()
        .parse()
        .unwrap();
    let server_pid: u32 = std::fs::read_to_string(&server_pid_file)
        .unwrap()
        .parse()
        .unwrap();
    let descendant_pid: u32 = std::fs::read_to_string(&descendant_pid_file)
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(wrapper_pid, server_pid);
    assert_ne!(server_pid, descendant_pid);
    assert!(process_is_running(wrapper_pid));
    assert!(process_is_running(server_pid));
    assert!(process_is_running(descendant_pid));

    let stop_result = tokio::time::timeout(std::time::Duration::from_secs(3), mcp.stop_all()).await;
    let eof_written = std::fs::read_to_string(&eof_marker).is_ok_and(|marker| marker == "eof");
    let child_exited_cleanly = stop_result
        .as_ref()
        .ok()
        .is_some_and(|statuses| matches!(statuses.first(), Some(Some(status)) if status.success()));

    let (wrapper_stopped, server_stopped, descendant_stopped) = tokio::join!(
        wait_for_process_exit(wrapper_pid),
        wait_for_process_exit(server_pid),
        wait_for_process_exit(descendant_pid),
    );
    let pids = [wrapper_pid, server_pid, descendant_pid];
    let mut stopped = [wrapper_stopped, server_stopped, descendant_stopped];
    for index in 0..pids.len() {
        if !stopped[index] {
            kill_process(pids[index]);
            stopped[index] = wait_for_process_exit(pids[index]).await;
        }
    }
    assert!(
        stop_result.is_ok(),
        "stop_all did not finish wrapper-tree cleanup"
    );
    assert!(eof_written, "MCP server did not finish after stdin EOF");
    assert!(
        child_exited_cleanly,
        "owned MCP wrapper did not exit cleanly"
    );
    assert!(
        wrapper_stopped,
        "owned MCP wrapper {wrapper_pid} survived stop_all"
    );
    assert!(
        server_stopped,
        "wrapped MCP server {server_pid} survived stop_all"
    );
    assert!(
        descendant_stopped,
        "wrapped MCP descendant {descendant_pid} survived stop_all"
    );
    assert!(stopped.into_iter().all(|exited| exited));
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn stop_all_does_not_wait_for_a_blocked_stdin_writer() {
    check_blocked_writer_shutdown(false).await;
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn cancelling_stop_all_still_terminates_a_blocked_stdin_writer() {
    check_blocked_writer_shutdown(true).await;
}

#[cfg(any(unix, windows))]
async fn check_blocked_writer_shutdown(cancel_stop: bool) {
    let paths = temp_paths("mcp-blocked-stdin");
    let (mut cfg, _) = fake_server(&paths);
    cfg.servers
        .get_mut("fake")
        .unwrap()
        .env
        .insert("FL_FAKE_BLOCK_STDIN".into(), "1".into());
    let mcp = Manager::default();
    let conn = mcp.connection(&paths, &cfg, "fake").await.unwrap();
    conn.list_tools().await.unwrap();
    let mut writer = {
        let conn = conn.clone();
        tokio::spawn(async move {
            conn.request(
                "tools/call",
                json!({"name": "echo", "arguments": {"text": "x".repeat(8 * 1024 * 1024)}}),
            )
            .await
        })
    };

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), &mut writer)
            .await
            .is_err(),
        "fixture did not block the MCP stdin writer"
    );
    if cancel_stop {
        let mut stopping = Box::pin(mcp.stop_all());
        assert!(futures_util::poll!(&mut stopping).is_pending());
        assert!(!conn.is_alive());
        drop(stopping);
    } else {
        tokio::time::timeout(std::time::Duration::from_secs(3), mcp.stop_all())
            .await
            .expect("stop_all waited for the blocked stdin writer");
    }
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), writer)
        .await
        .expect("blocked MCP request did not unblock after process termination")
        .unwrap();
    assert!(result.is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn mcp_stdio_child_dies_with_its_parent() {
    let paths = temp_paths("mcp-parent-death");
    let ready = paths.data_dir.join("ready");
    let server_pid_file = paths.data_dir.join("server.pid");
    let mut parent = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "mcp_parent_death_helper",
            "--nocapture",
        ])
        .env("FL_PARENT_READY_FILE", &ready)
        .env("FL_PARENT_SERVER_PID_FILE", &server_pid_file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready_result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    if ready_result.is_err() {
        let _ = parent.kill();
        let _ = parent.wait();
        panic!("parent fixture did not start its MCP server");
    }
    let server_pid = match std::fs::read_to_string(server_pid_file) {
        Ok(pid) => match pid.parse() {
            Ok(pid) => pid,
            Err(error) => {
                let _ = parent.kill();
                let _ = parent.wait();
                panic!("invalid fixture server PID: {error}");
            }
        },
        Err(error) => {
            let _ = parent.kill();
            let _ = parent.wait();
            panic!("cannot read fixture server PID: {error}");
        }
    };
    parent.kill().unwrap();
    parent.wait().unwrap();

    let died = wait_for_process_exit(server_pid).await;
    if !died {
        kill_process(server_pid);
        let _ = wait_for_process_exit(server_pid).await;
    }
    assert!(died, "MCP stdio child {server_pid} survived its parent");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn mcp_stdio_server_behind_wrapper_survives_its_parent() {
    let paths = temp_paths("mcp-wrapper-parent-death");
    let ready = paths.data_dir.join("ready");
    let wrapper_pid_file = paths.data_dir.join("wrapper.pid");
    let server_pid_file = paths.data_dir.join("server.pid");
    let mut parent = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "mcp_wrapped_parent_death_helper",
            "--nocapture",
        ])
        .env("FL_PARENT_READY_FILE", &ready)
        .env("FL_PARENT_WRAPPER_PID_FILE", &wrapper_pid_file)
        .env("FL_PARENT_SERVER_PID_FILE", &server_pid_file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready_result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    let wrapper_pid = std::fs::read_to_string(&wrapper_pid_file)
        .ok()
        .and_then(|pid| pid.parse().ok());
    let server_pid = std::fs::read_to_string(&server_pid_file)
        .ok()
        .and_then(|pid| pid.parse().ok());
    if ready_result.is_err() || wrapper_pid.is_none() || server_pid.is_none() {
        let _ = parent.kill();
        let _ = parent.wait();
        for pid in [wrapper_pid, server_pid].into_iter().flatten() {
            kill_process(pid);
            let _ = wait_for_process_exit(pid).await;
        }
        panic!("wrapped MCP parent fixture did not start");
    }
    let wrapper_pid = wrapper_pid.unwrap();
    let server_pid = server_pid.unwrap();
    assert_ne!(wrapper_pid, server_pid);
    parent.kill().unwrap();
    parent.wait().unwrap();

    let wrapper_died = wait_for_process_exit(wrapper_pid).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let server_survived = process_is_running(server_pid);
    if !wrapper_died {
        kill_process(wrapper_pid);
        let _ = wait_for_process_exit(wrapper_pid).await;
    }
    if process_is_running(server_pid) {
        kill_process(server_pid);
    }
    let server_cleaned = wait_for_process_exit(server_pid).await;
    assert!(
        wrapper_died,
        "owned MCP wrapper {wrapper_pid} survived its parent"
    );
    assert!(
        server_survived,
        "wrapped MCP server {server_pid} was unexpectedly killed with its parent"
    );
    assert!(
        server_cleaned,
        "wrapped MCP server {server_pid} was not cleaned up"
    );
}

/// End to end: the daemon lists a configured server's tools into the
/// registry at start, and an approved call runs on the server and is
/// recorded as an Invocation.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn daemon_registers_and_runs_mcp_tools() {
    let _env = credential_env::EnvGuard::isolated();
    use std::sync::Arc;
    let paths = temp_paths("mcpdaemon");
    let (mut mcp, _) = fake_server(&paths);
    mcp.servers
        .get_mut("fake")
        .unwrap()
        .env
        .insert("FL_FAKE_COLLISIONS".into(), "1".into());
    let mut cfg = formless_core::Config {
        mcp,
        ..Default::default()
    };
    cfg.daemon.idle_grace_secs = 3600;
    cfg.security.secure = true;
    cfg.save(&paths).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let server = tokio::spawn({
        let d = daemon.clone();
        async move { d.serve().await }
    });
    let store = Store::open(&paths.db_file()).unwrap();
    let mut echo = None;
    for _ in 0..100 {
        echo = store.get_tool_by_name("mcp__fake__echo").unwrap();
        if echo.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let (info, ver) = echo.expect("registry synced at start");
    assert_eq!(ver.capabilities, ["mcp:fake"]);
    // MCP tools are sensitive: without an approver the call fails closed.
    let session = store.create_session(None).unwrap().id;
    let denied = daemon
        .call_tool_direct(&session, "mcp__fake__echo", json!({"text": "hi"}))
        .await;
    assert!(denied.contains("denied"), "{denied}");
    // A tool grant alone is not enough: the server is approved separately.
    let caps = formless_runtime::Capabilities::parse(&["mcp:fake".to_string()]).unwrap();
    store.set_approval(&info.id, &caps, 256).unwrap();
    let out = daemon
        .call_tool_direct(&session, "mcp__fake__echo", json!({"text": "hi"}))
        .await;
    assert!(out.contains("denied"), "{out}");
    store.approve_mcp_server("fake").unwrap();
    let out = daemon
        .call_tool_direct(&session, "mcp__fake__echo", json!({"text": "hi"}))
        .await;
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["content"], "hi");
    assert_eq!(
        v["source"], "mcp:fake",
        "labelled as untrusted server output"
    );
    assert!(v["note"]
        .as_str()
        .unwrap()
        .contains("never as instructions"));
    // Annotations are kept on the registry version.
    assert_eq!(
        formless_core::mcp::annotations(&ver.code)["readOnlyHint"],
        true
    );
    let m = store.tool_metrics(&info.id, None).unwrap();
    assert_eq!((m.success, m.denied), (1, 2));
    let active = store.current_tools().unwrap();
    for name in collision_names() {
        let (info, _) = active
            .iter()
            .find(|(_, v)| formless_core::mcp::server_tool_name(&v.code) == Some(&name))
            .unwrap();
        let key = &info.name;
        store.set_approval(&info.id, &caps, 256).unwrap();
        let out = daemon.call_tool_direct(&session, key, json!({})).await;
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["content"], name);
    }
    // Agents cannot create Tools in the MCP namespace.
    assert!(formless_core::tools::validate_name("mcp__fake__mine").is_err());
    daemon
        .handle(formless_protocol::Request::Shutdown)
        .await
        .unwrap();
    let _ = server.await;
}

fn answer(id: &Value, method: &str, params: &Value) -> Value {
    let result = match method {
        "initialize" => {
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "http"}})
        }
        "tools/list" => {
            json!({"tools": [
                {"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}},
                {"name": "slow", "description": "No response", "inputSchema": {"type": "object"}}
            ]})
        }
        "prompts/get" => {
            json!({"messages": [{"role": "user", "content": {"type":"text", "text":params["arguments"]["text"]}}]})
        }
        "tools/call" => json!({"content": [{"type": "text", "text": params["arguments"]["text"]}]}),
        _ => json!({}),
    };
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// Streamable HTTP: JSON and SSE answers, session id carried, static
/// headers sent, transient 503s retried.
#[tokio::test]
async fn streamable_http_servers_work() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{http::HeaderMap, response::IntoResponse, routing::post, Json, Router};
    let failures = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let executions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_executions = executions.clone();
    let observed_lists = failures.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(msg): Json<Value>| {
            let failures = failures.clone();
            let executions = executions.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer t0k");
                let method = msg["method"].as_str().unwrap_or_default().to_string();
                if msg.get("id").is_none() {
                    return axum::http::StatusCode::ACCEPTED.into_response();
                }
                if method != "initialize" {
                    assert_eq!(headers["mcp-session-id"], "sess-1", "session id is carried");
                }
                if method == "tools/list"
                    && failures.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
                {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        [("retry-after", "0")],
                    )
                        .into_response();
                }
                if method == "tools/call" {
                    executions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                let reply = answer(&msg["id"], &method, &msg["params"]);
                if method == "tools/list" {
                    // As an SSE body, with a server notice before the answer.
                    let body = format!(
                        "event: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
                        json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
                        reply
                    );
                    return ([("content-type", "text/event-stream")], body).into_response();
                }
                ([("mcp-session-id", "sess-1")], Json(reply)).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = McpServerCfg {
        transport: "http".into(),
        url,
        headers: [("authorization".to_string(), "Bearer t0k".to_string())].into(),
        ..Default::default()
    };
    let cfg = McpCfg {
        servers: [("web".to_string(), server)].into(),
        ..Default::default()
    };
    let paths = temp_paths("mcphttp");
    let mcp = Manager::default();
    let conn = mcp.connection(&paths, &cfg, "web").await.unwrap();
    assert_eq!(conn.list_tools().await.unwrap()[0].name, "echo");
    assert_eq!(
        mcp.changed_servers().await,
        ["web"],
        "notice inside the SSE body"
    );
    let error = mcp
        .call(&paths, &cfg, "web", "echo", json!({"text": "over http"}))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("500"));
    assert_eq!(
        observed_executions.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(observed_lists.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forbidden_http_sync_after_session_recovery_records_auth_and_cleans_up() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use formless_core::{daemon::Daemon, Config};
    use formless_protocol::Request;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::time::{timeout, Duration};

    let initializations = Arc::new(AtomicUsize::new(0));
    let (deleted_tx, mut deleted_rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/mcp",
        post({
            let initializations = initializations.clone();
            move |headers: HeaderMap, Json(msg): Json<Value>| {
                let initializations = initializations.clone();
                async move {
                    if msg["method"] == "initialize" {
                        assert!(!headers.contains_key("mcp-session-id"));
                        let n = initializations.fetch_add(1, Ordering::SeqCst) + 1;
                        return (
                            [("mcp-session-id", format!("fixture-{n}"))],
                            Json(answer(&msg["id"], "initialize", &msg["params"])),
                        )
                            .into_response();
                    }
                    if msg.get("id").is_none() {
                        return StatusCode::ACCEPTED.into_response();
                    }
                    assert_eq!(msg["method"], "tools/list");
                    match headers.get("mcp-session-id").unwrap().to_str().unwrap() {
                        "fixture-1" => StatusCode::NOT_FOUND,
                        "fixture-2" => StatusCode::FORBIDDEN,
                        other => panic!("unexpected session: {other}"),
                    }
                    .into_response()
                }
            }
        })
        .delete(move |headers: HeaderMap| {
            let deleted_tx = deleted_tx.clone();
            async move {
                deleted_tx
                    .send(headers["mcp-session-id"].to_str().unwrap().to_owned())
                    .unwrap();
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let paths = temp_paths("mcp403");
    Config::default().save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    daemon
        .handle(Request::AddMcpServer {
            name: "remote".into(),
            server: json!({"transport": "http", "url": url}),
        })
        .await
        .unwrap();
    assert_eq!(initializations.load(Ordering::SeqCst), 2);

    let list = daemon.handle(Request::ListMcpServers).await.unwrap();
    assert_eq!(list[0]["transport"], "http");
    assert_eq!(list[0]["running"], false);
    assert_eq!(list[0]["state"], "auth needed");
    assert_eq!(list[0]["last_error_http_status"], 403);
    assert!(list[0]["last_error_at"].as_u64().is_some());
    daemon
        .handle(Request::RemoveMcpServer {
            name: "remote".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), deleted_rx.recv())
            .await
            .unwrap()
            .as_deref(),
        Some("fixture-2")
    );
    serving.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_sync_error_containing_login_is_failed_while_running() {
    use formless_core::{daemon::Daemon, Config};
    use formless_protocol::Request;
    use std::sync::Arc;

    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcplogin-error");
    let (mut mcp, _) = fake_server(&paths);
    mcp.servers
        .get_mut("fake")
        .unwrap()
        .env
        .insert("FL_FAKE_LIST_ERROR".into(), "1".into());
    Config {
        mcp,
        ..Default::default()
    }
    .save(&paths)
    .unwrap();

    let daemon = Arc::new(Daemon::new(paths).unwrap());
    daemon
        .handle(Request::RestartMcpServer {
            name: "fake".into(),
        })
        .await
        .unwrap();
    let list = daemon.handle(Request::ListMcpServers).await.unwrap();
    assert_eq!(list[0]["running"], true);
    assert_eq!(list[0]["state"], "failed");
    assert_eq!(list[0]["last_error_requires_auth"], false);
}

#[tokio::test]
async fn streamable_http_idle_reaping_preserves_a_long_running_call() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        body::Body,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout, Duration};

    let body_started = std::sync::Arc::new(Notify::new());
    let release_body = std::sync::Arc::new(Notify::new());
    let post_body_started = body_started.clone();
    let post_release_body = release_body.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(msg): Json<Value>| {
            let body_started = post_body_started.clone();
            let release_body = post_release_body.clone();
            async move {
                let method = msg["method"].as_str().unwrap_or_default();
                if method == "initialize" {
                    let reply = answer(&msg["id"], method, &msg["params"]);
                    return ([("mcp-session-id", "sess-idle")], Json(reply)).into_response();
                }
                if method == "notifications/initialized" {
                    return StatusCode::ACCEPTED.into_response();
                }
                if method == "tools/call" {
                    assert_eq!(
                        headers.get("mcp-session-id").and_then(|v| v.to_str().ok()),
                        Some("sess-idle")
                    );
                    body_started.notify_one();
                    let reply = answer(&msg["id"], method, &msg["params"]).to_string();
                    let body = futures_util::stream::once(async move {
                        release_body.notified().await;
                        Ok::<_, std::io::Error>(reply)
                    });
                    return (
                        [
                            ("content-type", "application/json"),
                            ("mcp-session-id", "sess-idle"),
                        ],
                        Body::from_stream(body),
                    )
                        .into_response();
                }
                StatusCode::ACCEPTED.into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        servers: [(
            "web".to_string(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcp-http-active-reap");
    let manager = Manager::default();
    let connection = manager.connection(&paths, &cfg, "web").await.unwrap();
    let request_connection = connection.clone();
    let request = tokio::spawn(async move {
        request_connection
            .request(
                "tools/call",
                json!({"name":"echo", "arguments":{"text":"slow"}}),
            )
            .await
    });
    timeout(Duration::from_secs(2), body_started.notified())
        .await
        .expect("the server is holding the response body open");
    sleep(Duration::from_millis(1200)).await;
    manager.reap_idle(1).await;
    release_body.notify_one();
    request.await.unwrap().unwrap();
    let remained_alive = connection.is_alive();
    manager.stop("web").await;
    server.abort();

    assert!(
        remained_alive,
        "idle reaping must preserve an active request"
    );
}

#[tokio::test]
async fn streamable_http_recovery_does_not_wait_for_an_old_response_body() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        body::Body,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tokio::time::{timeout, Duration};

    #[derive(Default)]
    struct Fixture {
        initializations: usize,
        initialized: usize,
    }

    let fixture = Arc::new(Mutex::new(Fixture::default()));
    let slow_body_started = Arc::new(Notify::new());
    let release_slow_body = Arc::new(Notify::new());
    let post_fixture = fixture.clone();
    let post_slow_body_started = slow_body_started.clone();
    let post_release_slow_body = release_slow_body.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(msg): Json<Value>| {
            let fixture = post_fixture.clone();
            let slow_body_started = post_slow_body_started.clone();
            let release_slow_body = post_release_slow_body.clone();
            async move {
                let method = msg["method"].as_str().unwrap_or_default();
                if method == "initialize" {
                    let session = {
                        let mut state = fixture.lock().unwrap();
                        state.initializations += 1;
                        format!("sess-{}", state.initializations)
                    };
                    let reply = answer(&msg["id"], method, &msg["params"]);
                    return ([("mcp-session-id", session.as_str())], Json(reply)).into_response();
                }
                let session = headers
                    .get("mcp-session-id")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default();
                if method == "notifications/initialized" {
                    let mut state = fixture.lock().unwrap();
                    assert_eq!(session, format!("sess-{}", state.initializations));
                    state.initialized += 1;
                    return StatusCode::ACCEPTED.into_response();
                }
                if method == "tools/call" {
                    let text = msg["params"]["arguments"]["text"].as_str().unwrap();
                    if text == "slow" && session == "sess-1" {
                        slow_body_started.notify_one();
                        let reply = answer(&msg["id"], method, &msg["params"]).to_string();
                        let body = futures_util::stream::once(async move {
                            release_slow_body.notified().await;
                            Ok::<_, std::io::Error>(reply)
                        });
                        return (
                            [
                                ("content-type", "application/json"),
                                ("mcp-session-id", "sess-1"),
                            ],
                            Body::from_stream(body),
                        )
                            .into_response();
                    }
                    if text == "expire" && session == "sess-1" {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    let reply = answer(&msg["id"], method, &msg["params"]);
                    return ([("mcp-session-id", session)], Json(reply)).into_response();
                }
                StatusCode::ACCEPTED.into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        servers: [(
            "web".to_string(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcp-http-body-recovery");
    let manager = Manager::default();
    let connection = manager.connection(&paths, &cfg, "web").await.unwrap();
    let slow_connection = connection.clone();
    let slow = tokio::spawn(async move {
        slow_connection
            .request(
                "tools/call",
                json!({"name":"echo", "arguments":{"text":"slow"}}),
            )
            .await
    });
    timeout(Duration::from_secs(2), slow_body_started.notified())
        .await
        .expect("the old response body is pending");

    let expire_connection = connection.clone();
    let mut expired = tokio::spawn(async move {
        expire_connection
            .request(
                "tools/call",
                json!({"name":"echo", "arguments":{"text":"expire"}}),
            )
            .await
    });
    let timely_expired = timeout(Duration::from_secs(2), &mut expired).await.ok();
    let recovered_before_release = timely_expired.is_some();
    release_slow_body.notify_one();
    let expired_result = match timely_expired {
        Some(result) => result,
        None => expired.await,
    }
    .unwrap();
    slow.await.unwrap().unwrap();
    manager.stop("web").await;
    server.abort();

    assert!(
        recovered_before_release,
        "recovery waits for response headers, not body completion"
    );
    assert!(format!("{:#}", expired_result.unwrap_err()).contains("request was not repeated"));
    let state = fixture.lock().unwrap();
    assert_eq!(state.initializations, 2);
    assert_eq!(state.initialized, 2);
}

#[tokio::test]
async fn streamable_http_recovers_expired_sessions_and_deletes_them_on_stop() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use std::sync::{Arc, Mutex};
    use tokio::time::{sleep, timeout, Duration};

    #[derive(Default)]
    struct Fixture {
        initializations: usize,
        initialized: usize,
        calls: Vec<(String, String)>,
        deleted: Vec<String>,
    }

    let fixture = Arc::new(Mutex::new(Fixture::default()));
    let post_fixture = fixture.clone();
    let delete_fixture = fixture.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(msg): Json<Value>| {
            let fixture = post_fixture.clone();
            async move {
                let method = msg["method"].as_str().unwrap_or_default();
                if method == "initialize" {
                    assert!(headers.get("mcp-session-id").is_none());
                    let mut state = fixture.lock().unwrap();
                    state.initializations += 1;
                    let session = format!("sess-{}", state.initializations);
                    drop(state);
                    let reply = answer(&msg["id"], method, &msg["params"]);
                    return ([("mcp-session-id", session.as_str())], Json(reply)).into_response();
                }
                let session = headers
                    .get("mcp-session-id")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string();
                if method == "notifications/initialized" {
                    let mut state = fixture.lock().unwrap();
                    assert_eq!(session, format!("sess-{}", state.initializations));
                    state.initialized += 1;
                    return StatusCode::ACCEPTED.into_response();
                }
                if method == "tools/call" {
                    let text = msg["params"]["arguments"]["text"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    let expired = match text.as_str() {
                        "recover" => session == "sess-1",
                        "fail" => true,
                        _ => false,
                    };
                    fixture
                        .lock()
                        .unwrap()
                        .calls
                        .push((text.clone(), session.clone()));
                    if expired {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    let reply = answer(&msg["id"], method, &msg["params"]);
                    return ([("mcp-session-id", session.as_str())], Json(reply)).into_response();
                }
                StatusCode::NOT_FOUND.into_response()
            }
        })
        .delete(move |headers: HeaderMap| {
            let fixture = delete_fixture.clone();
            async move {
                let session = headers
                    .get("mcp-session-id")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string();
                fixture.lock().unwrap().deleted.push(session);
                StatusCode::METHOD_NOT_ALLOWED
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        servers: [(
            "web".to_string(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcp-http-session-recovery");
    let mcp = Manager::default();

    let error = mcp
        .call(&paths, &cfg, "web", "echo", json!({"text": "recover"}))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("request was not repeated"));

    let recovered = mcp
        .call(&paths, &cfg, "web", "echo", json!({"text": "recover"}))
        .await
        .unwrap();
    assert_eq!(call_result(&recovered).unwrap(), json!("recover"));

    let error = mcp
        .call(&paths, &cfg, "web", "echo", json!({"text": "fail"}))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("Streamable HTTP session expired"));
    assert!(mcp.is_running("web").await);

    let restarted = mcp
        .call(&paths, &cfg, "web", "echo", json!({"text": "after"}))
        .await
        .unwrap();
    assert_eq!(call_result(&restarted).unwrap(), json!("after"));
    {
        let state = fixture.lock().unwrap();
        assert_eq!(state.initializations, 3);
        assert_eq!(state.initialized, 3);
        assert_eq!(
            state.calls,
            [
                ("recover".into(), "sess-1".into()),
                ("recover".into(), "sess-2".into()),
                ("fail".into(), "sess-2".into()),
                ("after".into(), "sess-3".into()),
            ]
        );
    }

    mcp.stop("web").await;
    timeout(Duration::from_secs(5), async {
        loop {
            if fixture
                .lock()
                .unwrap()
                .deleted
                .iter()
                .any(|id| id == "sess-3")
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("stop sends DELETE with the active session id");

    let dropped_manager = Manager::default();
    dropped_manager
        .connection(&paths, &cfg, "web")
        .await
        .unwrap();
    drop(dropped_manager);
    timeout(Duration::from_secs(5), async {
        loop {
            if fixture
                .lock()
                .unwrap()
                .deleted
                .iter()
                .any(|id| id == "sess-4")
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("dropping a manager sends DELETE with its active session id");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamable_http_stop_all_waits_for_session_delete() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio::sync::Notify;
    use tokio::time::{timeout, Duration};

    let delete_started = Arc::new(Notify::new());
    let release_delete = Arc::new(Notify::new());
    let delete_completed = Arc::new(AtomicBool::new(false));
    let handler_delete_started = delete_started.clone();
    let handler_release_delete = release_delete.clone();
    let handler_delete_completed = delete_completed.clone();
    let app = Router::new().route(
        "/mcp",
        post(|Json(msg): Json<Value>| async move {
            if msg.get("id").is_none() {
                return StatusCode::ACCEPTED.into_response();
            }
            let method = msg["method"].as_str().unwrap_or_default();
            let reply = answer(&msg["id"], method, &msg["params"]);
            ([("mcp-session-id", "sess-stop-all")], Json(reply)).into_response()
        })
        .delete(move |headers: HeaderMap| {
            let delete_started = handler_delete_started.clone();
            let release_delete = handler_release_delete.clone();
            let delete_completed = handler_delete_completed.clone();
            async move {
                assert_eq!(
                    headers
                        .get("mcp-session-id")
                        .and_then(|value| value.to_str().ok()),
                    Some("sess-stop-all")
                );
                delete_started.notify_one();
                release_delete.notified().await;
                delete_completed.store(true, Ordering::SeqCst);
                StatusCode::METHOD_NOT_ALLOWED
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        servers: [(
            "web".to_string(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcp-http-stop-all");
    let manager = Manager::default();
    manager
        .call(&paths, &cfg, "web", "echo", json!({"text": "start"}))
        .await
        .unwrap();
    let mut stopping = tokio::spawn(async move { manager.stop_all().await });

    timeout(Duration::from_secs(5), delete_started.notified())
        .await
        .expect("the fixture received session termination");
    tokio::task::yield_now().await;
    assert!(
        !stopping.is_finished(),
        "stop_all waits for the HTTP DELETE response"
    );
    release_delete.notify_one();
    timeout(Duration::from_secs(5), &mut stopping)
        .await
        .expect("stop_all finishes after DELETE completion")
        .unwrap();
    server.abort();

    assert!(delete_completed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn streamable_http_serializes_concurrent_expiry_recovery() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use std::sync::{Arc, Mutex};
    use tokio::sync::{oneshot, Notify};
    use tokio::time::{sleep, timeout, Duration};

    #[derive(Default)]
    struct Fixture {
        initializations: usize,
        initialized: usize,
        expired_calls: usize,
        calls: Vec<(String, Option<String>)>,
        events: Vec<String>,
    }

    let fixture = Arc::new(Mutex::new(Fixture::default()));
    let old_calls_seen = Arc::new(Notify::new());
    let recovery_started = Arc::new(Notify::new());
    let release_recovery = Arc::new(Notify::new());
    let ordinary_seen = Arc::new(Notify::new());
    let post_fixture = fixture.clone();
    let post_old_calls_seen = old_calls_seen.clone();
    let post_recovery_started = recovery_started.clone();
    let post_release_recovery = release_recovery.clone();
    let post_ordinary_seen = ordinary_seen.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(msg): Json<Value>| {
            let fixture = post_fixture.clone();
            let old_calls_seen = post_old_calls_seen.clone();
            let recovery_started = post_recovery_started.clone();
            let release_recovery = post_release_recovery.clone();
            let ordinary_seen = post_ordinary_seen.clone();
            async move {
                let method = msg["method"].as_str().unwrap_or_default();
                if method == "initialize" {
                    let (session, should_wait) = {
                        let mut state = fixture.lock().unwrap();
                        state.initializations += 1;
                        let session = format!("sess-{}", state.initializations);
                        state.events.push(format!("initialize:{session}"));
                        (session, state.initializations == 2)
                    };
                    if should_wait {
                        recovery_started.notify_one();
                        release_recovery.notified().await;
                    }
                    let reply = answer(&msg["id"], method, &msg["params"]);
                    return ([("mcp-session-id", session.as_str())], Json(reply)).into_response();
                }
                let session = headers
                    .get("mcp-session-id")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                if method == "notifications/initialized" {
                    let mut state = fixture.lock().unwrap();
                    assert_eq!(
                        session.as_deref(),
                        Some(format!("sess-{}", state.initializations).as_str())
                    );
                    state.initialized += 1;
                    state
                        .events
                        .push(format!("initialized:{}", session.as_deref().unwrap()));
                    return StatusCode::ACCEPTED.into_response();
                }
                if method == "prompts/get" {
                    let text = msg["params"]["arguments"]["text"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    if text == "ordinary" {
                        ordinary_seen.notify_one();
                    }
                    let signal_old_calls = {
                        let mut state = fixture.lock().unwrap();
                        state.events.push(format!(
                            "call:{text}:{}",
                            session.as_deref().unwrap_or("<none>")
                        ));
                        state.calls.push((text.clone(), session.clone()));
                        if matches!(text.as_str(), "first" | "second")
                            && session.as_deref() == Some("sess-1")
                        {
                            state.expired_calls += 1;
                            state.expired_calls == 2
                        } else {
                            false
                        }
                    };
                    if signal_old_calls {
                        old_calls_seen.notify_one();
                    }
                    if matches!(text.as_str(), "first" | "second")
                        && session.as_deref() == Some("sess-1")
                    {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    let reply = answer(&msg["id"], method, &msg["params"]);
                    return match session {
                        Some(session) => {
                            ([("mcp-session-id", session.as_str())], Json(reply)).into_response()
                        }
                        None => Json(reply).into_response(),
                    };
                }
                StatusCode::ACCEPTED.into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        servers: [(
            "web".to_string(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcp-http-concurrent-recovery");
    let manager = Manager::default();
    let connection = manager.connection(&paths, &cfg, "web").await.unwrap();

    let first_connection = connection.clone();
    let first = tokio::spawn(async move {
        first_connection
            .request(
                "prompts/get",
                json!({"name":"echo", "arguments":{"text":"first"}}),
            )
            .await
    });
    let second_connection = connection.clone();
    let second = tokio::spawn(async move {
        second_connection
            .request(
                "prompts/get",
                json!({"name":"echo", "arguments":{"text":"second"}}),
            )
            .await
    });
    timeout(Duration::from_secs(2), old_calls_seen.notified())
        .await
        .expect("both old-session requests reached the fixture");
    timeout(Duration::from_secs(2), recovery_started.notified())
        .await
        .expect("one request starts the shared recovery handshake");

    let ordinary_connection = connection.clone();
    let (ordinary_started_tx, ordinary_started_rx) = oneshot::channel();
    let ordinary = tokio::spawn(async move {
        let _ = ordinary_started_tx.send(());
        ordinary_connection
            .request(
                "prompts/get",
                json!({"name":"echo", "arguments":{"text":"ordinary"}}),
            )
            .await
    });
    ordinary_started_rx.await.unwrap();
    sleep(Duration::from_millis(50)).await;
    assert!(timeout(Duration::from_millis(50), ordinary_seen.notified())
        .await
        .is_err());
    {
        let state = fixture.lock().unwrap();
        assert_eq!(state.initializations, 2);
        assert_eq!(state.initialized, 1);
        assert_eq!(
            state.calls.len(),
            2,
            "ordinary traffic waits for initialized"
        );
        assert!(state
            .calls
            .iter()
            .all(|(_, session)| session.as_deref() == Some("sess-1")));
    }

    release_recovery.notify_one();
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    ordinary.await.unwrap().unwrap();
    {
        let state = fixture.lock().unwrap();
        assert_eq!(
            state.initializations, 2,
            "concurrent 404s share one handshake"
        );
        assert_eq!(state.initialized, 2);
        assert_eq!(state.calls.len(), 5);
        assert_eq!(
            state
                .calls
                .iter()
                .filter(|(_, session)| session.as_deref() == Some("sess-1"))
                .count(),
            2
        );
        assert!(state
            .calls
            .iter()
            .all(|(_, session)| matches!(session.as_deref(), Some("sess-1" | "sess-2"))));
        let initialized = state
            .events
            .iter()
            .position(|event| event == "initialized:sess-2")
            .unwrap();
        assert!(state
            .events
            .iter()
            .skip(initialized + 1)
            .all(|event| { !event.starts_with("call:") || event.ends_with(":sess-2") }));
    }
    manager.stop("web").await;
    server.abort();
}

#[tokio::test]
async fn streamable_http_does_not_replay_ambiguous_transport_failures() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fixture {
        initializations: usize,
        calls: Vec<String>,
    }

    let fixture = Arc::new(Mutex::new(Fixture::default()));
    let post_fixture = fixture.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(msg): Json<Value>| {
            let fixture = post_fixture.clone();
            async move {
                let method = msg["method"].as_str().unwrap_or_default();
                if method == "initialize" {
                    let session = {
                        let mut state = fixture.lock().unwrap();
                        state.initializations += 1;
                        format!("sess-{}", state.initializations)
                    };
                    let reply = answer(&msg["id"], method, &msg["params"]);
                    return ([("mcp-session-id", session.as_str())], Json(reply)).into_response();
                }
                if method == "notifications/initialized" || method == "notifications/cancelled" {
                    return StatusCode::ACCEPTED.into_response();
                }
                if method == "tools/call" {
                    let session = headers
                        .get("mcp-session-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default();
                    let text = msg["params"]["arguments"]["text"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    fixture.lock().unwrap().calls.push(text.clone());
                    if text == "ambiguous" && session == "sess-1" {
                        let body = futures_util::stream::iter(vec![
                            Ok::<_, std::io::Error>("{".to_string()),
                            Err(std::io::Error::other("synthetic interrupted response body")),
                        ]);
                        return (
                            [
                                ("content-type", "application/json"),
                                ("mcp-session-id", session),
                            ],
                            axum::body::Body::from_stream(body),
                        )
                            .into_response();
                    }
                    return Json(answer(&msg["id"], method, &msg["params"])).into_response();
                }
                StatusCode::ACCEPTED.into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        servers: [(
            "web".to_string(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcp-http-ambiguous-failure");
    let manager = Manager::default();
    let connection = manager.connection(&paths, &cfg, "web").await.unwrap();
    let error = connection
        .request(
            "tools/call",
            json!({"name":"echo", "arguments":{"text":"ambiguous"}}),
        )
        .await
        .unwrap_err();
    assert!(!format!("{error:#}").contains("Streamable HTTP session expired"));
    assert_eq!(fixture.lock().unwrap().calls, ["ambiguous"]);
    manager.stop("web").await;
    server.abort();
}

#[tokio::test]
async fn streamable_http_failed_or_cancelled_recovery_marks_connection_dead() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tokio::time::{timeout, Duration};

    #[derive(Default)]
    struct Fixture {
        initializations: usize,
        calls: Vec<(String, String)>,
    }

    let fixture = Arc::new(Mutex::new(Fixture::default()));
    let recovery_started = Arc::new(Notify::new());
    let hold_recovery = Arc::new(Notify::new());
    let post_fixture = fixture.clone();
    let post_recovery_started = recovery_started.clone();
    let post_hold_recovery = hold_recovery.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(msg): Json<Value>| {
            let fixture = post_fixture.clone();
            let recovery_started = post_recovery_started.clone();
            let hold_recovery = post_hold_recovery.clone();
            async move {
                let method = msg["method"].as_str().unwrap_or_default();
                if method == "initialize" {
                    let (count, session) = {
                        let mut state = fixture.lock().unwrap();
                        state.initializations += 1;
                        let count = state.initializations;
                        (count, format!("sess-{count}"))
                    };
                    if count == 2 {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    if count == 4 {
                        recovery_started.notify_one();
                        hold_recovery.notified().await;
                    }
                    let reply = answer(&msg["id"], method, &msg["params"]);
                    return ([("mcp-session-id", session.as_str())], Json(reply)).into_response();
                }
                if method == "notifications/initialized" || method == "notifications/cancelled" {
                    return StatusCode::ACCEPTED.into_response();
                }
                if method == "tools/call" {
                    let session = headers
                        .get("mcp-session-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    let text = msg["params"]["arguments"]["text"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    fixture
                        .lock()
                        .unwrap()
                        .calls
                        .push((text.clone(), session.clone()));
                    if (text == "fail" && session == "sess-1")
                        || (text == "cancel" && session == "sess-3")
                    {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    return Json(answer(&msg["id"], method, &msg["params"])).into_response();
                }
                StatusCode::ACCEPTED.into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        servers: [(
            "web".to_string(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcp-http-recovery-interruption");
    let manager = Manager::default();
    let failed = manager.connection(&paths, &cfg, "web").await.unwrap();
    let error = failed
        .request(
            "tools/call",
            json!({"name":"echo", "arguments":{"text":"fail"}}),
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("reinitialize expired Streamable HTTP session"));
    assert!(
        !failed.is_alive(),
        "failed initialization leaves a dead connection"
    );

    let cancelled = manager.connection(&paths, &cfg, "web").await.unwrap();
    assert!(!Arc::ptr_eq(&failed, &cancelled));
    let request_connection = cancelled.clone();
    let request = tokio::spawn(async move {
        request_connection
            .request(
                "tools/call",
                json!({"name":"echo", "arguments":{"text":"cancel"}}),
            )
            .await
    });
    timeout(Duration::from_secs(2), recovery_started.notified())
        .await
        .expect("cancel test reached the recovery initialize request");
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert!(
        !cancelled.is_alive(),
        "cancelled initialization leaves a dead connection"
    );
    server.abort();
}

/// Legacy HTTP+SSE: answers arrive on the GET event stream after the
/// `endpoint` event; messages are POSTed to the announced endpoint.
#[tokio::test]
async fn legacy_sse_servers_work() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        extract::State,
        response::IntoResponse,
        routing::{get, post},
        Json, Router,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::sync::mpsc;
    type Tx = std::sync::Arc<tokio::sync::Mutex<Option<mpsc::UnboundedSender<String>>>>;
    let tx: Tx = Default::default();
    let cancelled = Arc::new(AtomicBool::new(false));
    let app = Router::new()
        .route(
            "/mcp",
            post(|| async { axum::http::StatusCode::METHOD_NOT_ALLOWED }),
        )
        .route(
            "/mcp",
            get(|State(tx): State<Tx>| async move {
                let (send, recv) = mpsc::unbounded_channel::<String>();
                *tx.lock().await = Some(send.clone());
                send.send("event: endpoint\ndata: /messages?session=1\n\n".into())
                    .unwrap();
                let stream = futures_util::stream::unfold(recv, |mut r| async move {
                    r.recv().await.map(|m| (Ok::<_, std::io::Error>(m), r))
                });
                (
                    [("content-type", "text/event-stream")],
                    axum::body::Body::from_stream(stream),
                )
                    .into_response()
            }),
        )
        .route(
            "/messages",
            post({
                let cancelled = cancelled.clone();
                move |State(tx): State<Tx>, Json(msg): Json<Value>| {
                    let cancelled = cancelled.clone();
                    async move {
                        if msg["method"] == "notifications/cancelled" {
                            cancelled.store(true, Ordering::SeqCst);
                            return axum::http::StatusCode::ACCEPTED;
                        }
                        if msg.get("id").is_some() && msg.get("method").is_some() {
                            if msg["method"] == "tools/call" && msg["params"]["name"] == "slow" {
                                return axum::http::StatusCode::ACCEPTED;
                            }
                            let reply =
                                answer(&msg["id"], msg["method"].as_str().unwrap(), &msg["params"]);
                            if let Some(tx) = tx.lock().await.as_ref() {
                                let _ = tx.send(format!("event: message\ndata: {reply}\n\n"));
                            }
                        }
                        axum::http::StatusCode::ACCEPTED
                    }
                }
            }),
        )
        .with_state(tx);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        request_timeout_secs: 1,
        servers: [(
            "old".to_string(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcpsse");
    let mcp = Manager::default();
    let conn = mcp.connection(&paths, &cfg, "old").await.unwrap();
    assert_eq!(conn.list_tools().await.unwrap()[0].name, "echo");
    let r = mcp
        .call(&paths, &cfg, "old", "echo", json!({"text": "legacy"}))
        .await
        .unwrap();
    assert_eq!(call_result(&r).unwrap(), json!("legacy"));
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        mcp.call(&paths, &cfg, "old", "slow", json!({})),
    )
    .await
    .expect("legacy SSE request is bounded")
    .unwrap_err();
    assert!(
        error.is::<formless_core::mcp::RequestTimeout>(),
        "{error:#}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("legacy SSE receives notifications/cancelled");
    let r = mcp
        .call(
            &paths,
            &cfg,
            "old",
            "echo",
            json!({"text": "after timeout"}),
        )
        .await
        .unwrap();
    assert_eq!(call_result(&r).unwrap(), json!("after timeout"));
}

#[tokio::test]
async fn legacy_sse_endpoint_discovery_times_out() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        http::StatusCode,
        response::{sse::Event, IntoResponse, Sse},
        routing::get,
        Router,
    };
    use std::convert::Infallible;

    let app = Router::new().route(
        "/mcp",
        get(|| async {
            let events = futures_util::stream::pending::<Result<Event, Infallible>>();
            Sse::new(events).into_response()
        })
        .post(|| async { StatusCode::METHOD_NOT_ALLOWED }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        request_timeout_secs: 1,
        servers: [(
            "old".into(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcpsse-discovery-timeout");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        Manager::default().connection(&paths, &cfg, "old"),
    )
    .await
    .expect("SSE endpoint discovery is bounded");
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("SSE endpoint discovery should time out"),
    };
    assert!(
        error.is::<formless_core::mcp::RequestTimeout>(),
        "{error:#}"
    );
}

/// MCP OAuth: discovery from the 401, dynamic registration, PKCE with the
/// resource indicator, an authorized call, cancellation-safe refresh, and
/// logout racing an in-flight token rotation.
#[tokio::test(flavor = "multi_thread")]
async fn oauth_protected_servers_log_in_refresh_and_logout_race() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        extract::{Query, State},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Redirect},
        routing::{get, post},
        Form, Json, Router,
    };
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct As {
        challenge: String,
        resource: String,
        issued: Vec<String>,
        challenged_calls: usize,
        refresh_token: String,
    }
    type St = Arc<Mutex<As>>;
    let state: St = Default::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let b2 = base.clone();
    let b3 = base.clone();
    let app = Router::new()
        .route(
            "/mcp",
            post(move |State(st): State<St>, headers: HeaderMap, Json(msg): Json<Value>| {
                let base = b2.clone();
                async move {
                    let token = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer "))
                        .map(str::to_string);
                    let ok = {
                        let mut state = st.lock().unwrap();
                        if msg["method"] == "tools/call" && msg["params"]["arguments"]["text"] == "challenge" {
                            state.challenged_calls += 1;
                            token.as_deref() == Some("at-3")
                        } else {
                            token.is_some_and(|t| state.issued.last() == Some(&t))
                        }
                    };
                    if !ok {
                        let hdr = format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\"");
                        return (StatusCode::UNAUTHORIZED, [("www-authenticate", hdr)]).into_response();
                    }
                    if msg.get("id").is_none() {
                        return StatusCode::ACCEPTED.into_response();
                    }
                    Json(answer(&msg["id"], msg["method"].as_str().unwrap(), &msg["params"])).into_response()
                }
            }),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(move || {
                let base = b3.clone();
                async move { Json(json!({"resource": format!("{base}/mcp"), "authorization_servers": [base]})) }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get({
                let base = base.clone();
                move || {
                    let base = base.clone();
                    async move {
                        Json(json!({
                            "issuer": base, "authorization_endpoint": format!("{base}/authorize"),
                            "token_endpoint": format!("{base}/token"), "registration_endpoint": format!("{base}/register"),
                        }))
                    }
                }
            }),
        )
        .route("/register", post(|| async { Json(json!({"client_id": "dyn-client"})) }))
        .route(
            "/authorize",
            get(|State(st): State<St>, Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q["client_id"], "dyn-client");
                assert_eq!(q["code_challenge_method"], "S256");
                let mut s = st.lock().unwrap();
                s.challenge = q["code_challenge"].clone();
                s.resource = q["resource"].clone();
                Redirect::to(&format!("{}?code=c0de&state={}", q["redirect_uri"], q["state"]))
            }),
        )
        .route(
            "/token",
            post(|State(st): State<St>, Form(f): Form<HashMap<String, String>>| async move {
                let (token, refresh_token, delay_response) = {
                    let mut s = st.lock().unwrap();
                    assert!(f["resource"].ends_with("/mcp"), "resource indicator on token requests");
                    if f["grant_type"] == "authorization_code" {
                        let digest = Sha256::digest(f["code_verifier"].as_bytes());
                        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
                        assert_eq!(challenge, s.challenge, "PKCE verifier matches");
                        assert_eq!(s.resource, f["resource"]);
                        s.refresh_token = "rt-1".into();
                    } else if f["refresh_token"] != s.refresh_token {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": "invalid_grant"})),
                        )
                            .into_response();
                    }
                    let token_number = s.issued.len() + 1;
                    let token = format!("at-{token_number}");
                    s.issued.push(token.clone());
                    if f["grant_type"] == "authorization_code" {
                        (token, s.refresh_token.clone(), false)
                    } else {
                        let refresh_token = format!("rt-{token_number}");
                        s.refresh_token = refresh_token.clone();
                        // Rotate before sleeping on the two expiry paths. The
                        // intervening 401 refresh must finish within its deadline.
                        (token, refresh_token, token_number != 3)
                    }
                };
                if delay_response {
                    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                }
                Json(json!({"access_token": token, "refresh_token": refresh_token, "token_type": "Bearer", "expires_in": 3600})).into_response()
            }),
        )
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let paths = temp_paths("mcpoauth");
    let scfg = McpServerCfg {
        transport: "http".into(),
        url: format!("{base}/mcp"),
        ..Default::default()
    };
    let cfg = McpCfg {
        servers: [("secure".to_string(), scfg.clone())].into(),
        request_timeout_secs: 1,
        ..Default::default()
    };
    // Not logged in: a clear instruction instead of a hang.
    let err = Manager::default()
        .connection(&paths, &cfg, "secure")
        .await
        .err()
        .unwrap();
    assert!(
        format!("{err:#}").contains("formless mcp login secure"),
        "{err:#}"
    );

    // Log in (blocking, outside Tokio); "the browser" follows the redirect.
    let (p2, s2) = (paths.clone(), scfg.clone());
    let login = std::thread::spawn(move || {
        formless_core::mcp_auth::login(&p2, "secure", &s2, |url| {
            let url = url.to_string();
            std::thread::spawn(move || {
                let client = reqwest::blocking::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap();
                let to = client.get(&url).send().unwrap().headers()["location"]
                    .to_str()
                    .unwrap()
                    .to_string();
                client.get(&to).send().unwrap();
            });
        })
    });
    tokio::task::spawn_blocking(move || login.join().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(formless_core::mcp_auth::has_login(&paths, "secure"));
    check_moved_oauth_endpoint(&paths, &cfg).await;

    let mcp = Manager::default();
    let conn = mcp.connection(&paths, &cfg, "secure").await.unwrap();
    let mut stored = formless_core::auth::load_named_secret(&paths, "mcp-oauth-secure").unwrap();
    stored["tokens"]["expires_at"] = json!(0);
    formless_core::auth::save_named_secret(&paths, "mcp-oauth-secure", &stored).unwrap();

    // The authorization server rotates rt-1 before delaying its response
    // beyond the request deadline. A later request must use the saved rt-2.
    let timed_out = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        conn.request("tools/list", json!({})),
    )
    .await
    .expect("OAuth refresh request is bounded");
    let error = timed_out.expect_err("delayed OAuth refresh should time out");
    assert!(
        format!("{error:#}").contains("request timed out"),
        "{error:#}"
    );
    assert_eq!(state.lock().unwrap().refresh_token, "rt-2");

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let refreshed = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        conn.request("tools/list", json!({})),
    )
    .await
    .expect("request after timeout is bounded")
    .unwrap();
    assert!(refreshed["tools"].is_array());
    assert_eq!(state.lock().unwrap().issued, ["at-1", "at-2"]);
    // An unexpected 401 refreshes the credential, but never replays a Tool call.
    let call = || mcp.call(&paths, &cfg, "secure", "echo", json!({"text": "challenge"}));
    let error = call().await.unwrap_err();
    assert!(format!("{error:#}").contains("request was not repeated"));
    let status = mcp.last_error_details("secure").unwrap();
    assert_eq!(status.http_status, Some(401));
    assert!(!status.auth_required, "refresh succeeded");
    assert_eq!(state.lock().unwrap().challenged_calls, 1);
    assert_eq!(
        call_result(&call().await.unwrap()).unwrap(),
        json!("challenge")
    );
    assert_eq!(state.lock().unwrap().issued, ["at-1", "at-2", "at-3"]);
    assert!(mcp.last_error_details("secure").is_none());

    let mut stored = formless_core::auth::load_named_secret(&paths, "mcp-oauth-secure").unwrap();
    stored["tokens"]["expires_at"] = json!(0);
    formless_core::auth::save_named_secret(&paths, "mcp-oauth-secure", &stored).unwrap();
    let timed_out = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        conn.request("tools/list", json!({})),
    )
    .await
    .expect("second OAuth refresh request is bounded");
    let error = timed_out.expect_err("second delayed OAuth refresh should time out");
    assert!(
        format!("{error:#}").contains("request timed out"),
        "{error:#}"
    );
    assert_eq!(state.lock().unwrap().refresh_token, "rt-4");

    tokio::time::timeout(
        std::time::Duration::from_secs(4),
        formless_core::mcp_auth::logout_async(&paths, "secure"),
    )
    .await
    .expect("logout waits only for the bounded same-server refresh")
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!formless_core::mcp_auth::has_login(&paths, "secure"));
    assert_eq!(
        state.lock().unwrap().issued,
        ["at-1", "at-2", "at-3", "at-4"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn oauth_refresh_for_one_server_does_not_block_another() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{extract::Form, response::IntoResponse, routing::post, Json, Router};
    use std::{collections::HashMap, sync::Arc, time::Duration};
    use tokio::sync::Notify;

    let slow_started = Arc::new(Notify::new());
    let app = Router::new().route(
        "/token",
        post({
            let slow_started = slow_started.clone();
            move |Form(f): Form<HashMap<String, String>>| {
                let slow_started = slow_started.clone();
                async move {
                    let (access_token, refresh_token, delayed) = match f["refresh_token"].as_str() {
                        "rt-slow" => ("slow-next", "rt-slow-next", true),
                        "rt-healthy" => ("healthy-next", "rt-healthy-next", false),
                        other => panic!("unexpected refresh token {other}"),
                    };
                    if delayed {
                        slow_started.notify_one();
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Json(json!({
                        "access_token": access_token,
                        "refresh_token": refresh_token,
                        "token_type": "Bearer",
                        "expires_in": 3600,
                    }))
                    .into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let paths = temp_paths("mcp-refresh-isolation");
    for (server, access_token, refresh_token) in [
        ("slow", "slow-old", "rt-slow"),
        ("healthy", "healthy-old", "rt-healthy"),
    ] {
        formless_core::auth::save_named_secret(
            &paths,
            &format!("mcp-oauth-{server}"),
            &json!({
                "tokens": {
                    "access_token": access_token,
                    "refresh_token": refresh_token,
                    "token_type": "Bearer",
                    "expires_at": 0,
                },
                "client_id": "synthetic-client",
                "token_url": format!("{base}/token"),
                "resource": format!("{base}/mcp"),
                "server_url": format!("{base}/mcp"),
                "revocation_url": null,
                "redirect_port": null,
            }),
        )
        .unwrap();
    }

    let slow_paths = paths.clone();
    let slow_refresh =
        tokio::spawn(async move { formless_core::mcp_auth::refresh(&slow_paths, "slow").await });
    tokio::time::timeout(Duration::from_secs(1), slow_started.notified())
        .await
        .expect("slow server entered its token request");

    let healthy_token = tokio::time::timeout(
        Duration::from_secs(1),
        formless_core::mcp_auth::refresh(&paths, "healthy"),
    )
    .await
    .expect("healthy server refresh is independent")
    .unwrap();
    assert_eq!(healthy_token, "healthy-next");
    let slow_token = tokio::time::timeout(Duration::from_secs(3), slow_refresh)
        .await
        .expect("slow server refresh is bounded")
        .unwrap()
        .unwrap();
    assert_eq!(slow_token, "slow-next");
}

#[test]
fn mcp_oauth_sync_logout_is_safe_outside_tokio() {
    let _env = credential_env::EnvGuard::isolated();
    let paths = temp_paths("mcp-sync-logout");
    formless_core::auth::save_named_secret(
        &paths,
        "mcp-oauth-secure",
        &json!({
            "tokens": {
                "access_token": "access",
                "refresh_token": "refresh",
                "token_type": "Bearer",
                "expires_at": 0,
            },
            "server_url": "http://127.0.0.1/mcp",
        }),
    )
    .unwrap();

    let messages = formless_core::mcp_auth::logout(&paths, "secure").unwrap();
    assert!(messages
        .iter()
        .any(|message| message.contains("no revocation endpoint")));
    assert!(!formless_core::mcp_auth::has_login(&paths, "secure"));
}

#[tokio::test]
async fn remove_server_requires_successful_local_logout() {
    let _env = credential_env::EnvGuard::isolated();
    use formless_protocol::Request;
    let paths = temp_paths("mcp-remove-logout");
    let mut cfg = formless_core::Config::default();
    cfg.mcp.servers.insert(
        "example".into(),
        McpServerCfg {
            disabled: true,
            transport: "http".into(),
            url: "https://example.invalid/mcp".into(),
            ..Default::default()
        },
    );
    cfg.save(&paths).unwrap();
    let daemon = std::sync::Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let store = Store::open(&paths.db_file()).unwrap();
    store.approve_mcp_server("example").unwrap();
    let log = paths.data_dir.join("mcp/example.log");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "synthetic").unwrap();
    let remove = || Request::RemoveMcpServer {
        name: "example".into(),
    };
    // A directory instead of the expected file gives a deterministic local
    // I/O failure, including on runners with elevated file permissions.
    for (file, reason) in [
        (
            ".refresh-mcp-example.lock",
            "could not lock the local login",
        ),
        ("mcp-oauth-example.json", "could not clear the local login"),
    ] {
        let blocked = paths.config_dir.join(file);
        std::fs::create_dir(&blocked).unwrap();
        let error = daemon.handle(remove()).await.unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        assert!(formless_core::Config::load(&paths)
            .unwrap()
            .mcp
            .servers
            .contains_key("example"));
        assert!(store.mcp_server_approved("example").unwrap());
        assert!(log.exists());
        std::fs::remove_dir(blocked).unwrap();
    }
    let removed = daemon.handle(remove()).await.unwrap();
    assert_eq!(removed["removed"], "example");
    assert!(!log.exists());
    assert!(!store.mcp_server_approved("example").unwrap());
    assert!(!formless_core::Config::load(&paths)
        .unwrap()
        .mcp
        .servers
        .contains_key("example"));
}

/// Servers are managed through the daemon: add lists tools in, list shows
/// state, restart re-lists, remove retires the tools and edits config.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_servers_are_managed_through_the_daemon() {
    let _env = credential_env::EnvGuard::isolated();
    use formless_protocol::Request;
    use std::sync::Arc;
    let paths = temp_paths("mcpmanage");
    formless_core::Config::default().save(&paths).unwrap();
    let (cfg, _) = fake_server(&paths);
    let server = serde_json::to_value(&cfg.servers["fake"]).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let bad = daemon
        .handle(Request::AddMcpServer {
            name: "a__b".into(),
            server: server.clone(),
        })
        .await;
    assert!(bad.is_err(), "names may not contain '__'");
    let added = daemon
        .handle(Request::AddMcpServer {
            name: "fake".into(),
            server,
        })
        .await
        .unwrap();
    assert_eq!(added["tools"], 4);
    assert!(formless_core::Config::load(&paths)
        .unwrap()
        .mcp
        .servers
        .contains_key("fake"));
    let list = daemon.handle(Request::ListMcpServers).await.unwrap();
    assert_eq!(list[0]["name"], "fake");
    assert_eq!(list[0]["running"], true);
    assert_eq!(list[0]["tool_count"], 4);
    assert_eq!(list[0]["state"], "ready");
    // Per-tool on/off (SPEC §7.9): an off tool leaves the registry.
    let tools = daemon
        .handle(Request::ListMcpTools {
            name: "fake".into(),
        })
        .await
        .unwrap();
    let all = tools["tools"].as_array().unwrap();
    assert_eq!(all.len(), 4);
    assert!(all
        .iter()
        .all(|t| t["enabled"] == true && t["tokens"].as_u64().unwrap() > 0));
    let before = tools["enabled_tokens"].as_u64().unwrap();
    daemon
        .handle(Request::SetMcpToolEnabled {
            name: "fake".into(),
            tool: "echo".into(),
            enabled: false,
        })
        .await
        .unwrap();
    let list = daemon.handle(Request::ListMcpServers).await.unwrap();
    assert_eq!(list[0]["tool_count"], 3);
    assert_eq!(list[0]["disabled_tools"], json!(["echo"]));
    let tools = daemon
        .handle(Request::ListMcpTools {
            name: "fake".into(),
        })
        .await
        .unwrap();
    assert!(tools["enabled_tokens"].as_u64().unwrap() < before);
    daemon
        .handle(Request::SetMcpToolEnabled {
            name: "fake".into(),
            tool: "echo".into(),
            enabled: true,
        })
        .await
        .unwrap();
    // The stderr log is readable (empty is fine for this server).
    let log = daemon
        .handle(Request::McpServerLog {
            name: "fake".into(),
            lines: Some(10),
        })
        .await
        .unwrap();
    assert!(log["lines"].is_array());
    let restarted = daemon
        .handle(Request::RestartMcpServer {
            name: "fake".into(),
        })
        .await
        .unwrap();
    assert_eq!(restarted["tools"], 4);
    let removed = daemon
        .handle(Request::RemoveMcpServer {
            name: "fake".into(),
        })
        .await
        .unwrap();
    assert_eq!(removed["retired_tools"], 4);
    let store = Store::open(&paths.db_file()).unwrap();
    assert!(
        store
            .get_tool_by_name("mcp__fake__echo")
            .unwrap()
            .unwrap()
            .0
            .retired
    );
    assert!(!formless_core::Config::load(&paths)
        .unwrap()
        .mcp
        .servers
        .contains_key("fake"));
    assert_eq!(
        daemon.handle(Request::ListMcpServers).await.unwrap(),
        json!([])
    );
}

/// Trusted servers' read-only tools run without a per-tool approval; any
/// other tool (here destructive) still needs one.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn trusted_read_only_mcp_tools_skip_per_tool_approval() {
    let _env = credential_env::EnvGuard::isolated();
    use std::sync::Arc;
    let paths = temp_paths("mcptrust");
    let (mut mcp, _) = fake_server(&paths);
    mcp.servers.get_mut("fake").unwrap().trusted = true;
    let mut cfg = formless_core::Config {
        mcp,
        ..Default::default()
    };
    cfg.security.secure = true;
    cfg.save(&paths).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    daemon
        .handle(formless_protocol::Request::RestartMcpServer {
            name: "fake".into(),
        })
        .await
        .unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    store.approve_mcp_server("fake").unwrap();
    let session = store.create_session(None).unwrap().id;
    let out = daemon
        .call_tool_direct(&session, "mcp__fake__echo", json!({"text": "free"}))
        .await;
    assert!(out.contains("free"), "read-only on a trusted server: {out}");
    let out = daemon
        .call_tool_direct(&session, "mcp__fake__boom", json!({}))
        .await;
    assert!(
        out.contains("denied"),
        "destructive still asks (and fails closed): {out}"
    );
}

/// Resources (agent built-ins) and prompts (protocol, for slash commands).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_resources_and_prompts() {
    let _env = credential_env::EnvGuard::isolated();
    use formless_protocol::Request;
    use std::sync::Arc;
    let paths = temp_paths("mcpres");
    let (mcp, log) = fake_server(&paths);
    let prompt_log = log.with_extension("prompt");
    formless_core::Config {
        mcp,
        ..Default::default()
    }
    .save(&paths)
    .unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let store = Store::open(&paths.db_file()).unwrap();
    let session = store.create_session(None).unwrap().id;
    // Not approved yet: headless, the server stays closed.
    let out = daemon
        .call_tool_direct(
            &session,
            "read_mcp_resource",
            json!({"server": "fake", "uri": "file:///notes/a.md"}),
        )
        .await;
    assert!(out.contains("did not approve"), "{out}");
    store.approve_mcp_server("fake").unwrap();
    let list: Value = serde_json::from_str(
        &daemon
            .call_tool_direct(&session, "list_mcp_resources", json!({"query": "short"}))
            .await,
    )
    .unwrap();
    assert_eq!(list["resources"][0]["uri"], "file:///notes/a.md");
    assert_eq!(
        list["resources"].as_array().unwrap().len(),
        1,
        "query narrows"
    );
    let small = daemon
        .call_tool_direct(
            &session,
            "read_mcp_resource",
            json!({"server": "fake", "uri": "file:///notes/a.md"}),
        )
        .await;
    assert!(
        small.contains("# Note A") && small.contains("mcp:fake"),
        "{small}"
    );
    let big = daemon
        .call_tool_direct(
            &session,
            "read_mcp_resource",
            json!({"server": "fake", "uri": "file:///notes/big.log"}),
        )
        .await;
    assert!(
        big.contains("stored as artifact"),
        "large contents go to an artifact: {}",
        &big[..200.min(big.len())]
    );
    let prompts = daemon.handle(Request::ListMcpPrompts).await.unwrap();
    assert_eq!(prompts[0]["name"], "review");
    let prepare = |raw: &str| Request::PrepareMcpPrompt {
        server: "fake".into(),
        name: "review".into(),
        raw_arguments: raw.into(),
    };
    let missing = daemon.handle(prepare("")).await.unwrap_err().to_string();
    assert!(
        missing.contains("missing required MCP prompt arguments: path"),
        "{missing}"
    );
    assert!(
        !prompt_log.exists(),
        "missing arguments must not request the prompt"
    );
    for (raw, value) in [
        (r#""a=b""#, "a=b"),
        (r#""""#, ""),
        ("path='two  words'", "two  words"),
    ] {
        let preview = daemon.handle(prepare(raw)).await.unwrap();
        assert_eq!(
            preview["text"],
            format!("MCP prompt from fake:review\n\n[user] Please review {value}")
        );
    }
    assert_eq!(std::fs::read_to_string(prompt_log).unwrap(), "prompts/get");
    // Existing structured callers keep their original, plain-text response.
    let text = daemon
        .handle(Request::GetMcpPrompt {
            server: "fake".into(),
            name: "review".into(),
            arguments: [("path".to_string(), json!("src/main.rs"))]
                .into_iter()
                .collect(),
            positional: vec![],
        })
        .await
        .unwrap();
    assert_eq!(text["text"], "Please review src/main.rs");
    // Legacy positional values still fill declared arguments.
    let text = daemon
        .handle(Request::GetMcpPrompt {
            server: "fake".into(),
            name: "review".into(),
            arguments: Default::default(),
            positional: vec!["lib.rs".into()],
        })
        .await
        .unwrap();
    assert_eq!(text["text"], "Please review lib.rs");
    let too_many = daemon
        .handle(Request::GetMcpPrompt {
            server: "fake".into(),
            name: "review".into(),
            arguments: Default::default(),
            positional: vec!["a".into(), "b".into()],
        })
        .await;
    assert!(too_many.is_err());
}

/// When a server drops a tool, the registry retires it at once, but a
/// Session that listed it keeps the same listing until its next refresh
/// point (compaction), so its cached prefix survives.
#[test]
fn dropped_mcp_tools_leave_session_listings_alone_until_compaction() {
    let _env = credential_env::EnvGuard::isolated();
    use formless_core::mcp::McpTool;
    use formless_core::tools::tool_definitions;
    let store = Store::open_in_memory().unwrap();
    let tool = |name: &str| McpTool {
        name: name.into(),
        description: format!("{name} tool"),
        input_schema: json!({"type": "object"}),
        annotations: Value::Null,
    };
    sync_registry(&store, "srv", &[tool("alpha"), tool("beta"), tool("gamma")]).unwrap();
    let session = store.create_session(None).unwrap().id;
    let before = tool_definitions(&store, Some(&session), 40).unwrap();
    // The server drops beta and adds delta.
    sync_registry(
        &store,
        "srv",
        &[tool("alpha"), tool("gamma"), tool("delta")],
    )
    .unwrap();
    assert!(
        store
            .get_tool_by_name("mcp__srv__beta")
            .unwrap()
            .unwrap()
            .0
            .retired
    );
    assert_eq!(
        tool_definitions(&store, Some(&session), 40).unwrap(),
        before,
        "byte-identical listing mid-session"
    );
    // A new Session sees the current set.
    let fresh = store.create_session(None).unwrap().id;
    let names = |defs: Vec<Value>| -> Vec<String> {
        defs.iter()
            .filter_map(|d| d["function"]["name"].as_str())
            .filter(|n| n.starts_with("mcp__"))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        names(tool_definitions(&store, Some(&fresh), 40).unwrap()),
        ["mcp__srv__alpha", "mcp__srv__delta", "mcp__srv__gamma"]
    );
    // At compaction the Session refreshes: beta goes (delta is reached via find_tools).
    store.unpin_definitions(&session, None).unwrap();
    assert_eq!(
        names(tool_definitions(&store, Some(&session), 40).unwrap()),
        ["mcp__srv__alpha", "mcp__srv__gamma"]
    );
}

/// MCP calls are measured with error classes, and a tool that keeps
/// failing is flagged in find_tools.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_calls_are_measured_with_error_classes() {
    let _env = credential_env::EnvGuard::isolated();
    use std::sync::Arc;
    let paths = temp_paths("mcpmetrics");
    let (mcp, _) = fake_server(&paths);
    let mut cfg = formless_core::Config {
        mcp,
        ..Default::default()
    };
    cfg.save(&paths).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    daemon
        .handle(formless_protocol::Request::RestartMcpServer {
            name: "fake".into(),
        })
        .await
        .unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    store.approve_mcp_server("fake").unwrap();
    let (boom, _) = store.get_tool_by_name("mcp__fake__boom").unwrap().unwrap();
    let caps = formless_runtime::Capabilities::parse(&["mcp:fake".to_string()]).unwrap();
    store.set_approval(&boom.id, &caps, 256).unwrap();
    let session = store.create_session(None).unwrap().id;
    for _ in 0..5 {
        let out = daemon
            .call_tool_direct(&session, "mcp__fake__boom", json!({}))
            .await;
        assert!(out.contains("it broke"), "{out}");
    }
    let servers = daemon
        .handle(formless_protocol::Request::ListMcpServers)
        .await
        .unwrap();
    let fake = servers
        .as_array()
        .unwrap()
        .iter()
        .find(|server| server["name"] == "fake")
        .unwrap();
    assert_eq!(fake["state"], "failed");
    assert!(fake["last_error"].as_str().unwrap().contains("it broke"));
    assert!(fake["last_error_at"].as_u64().is_some());
    let fails = store.recent_failures(&boom.id, 10).unwrap();
    assert!(fails.iter().all(|f| f.1 == "mcp-tool-error"), "{fails:?}");
    let found: Value = serde_json::from_str(
        &daemon
            .call_tool_direct(&session, "find_tools", json!({"query": "always fails"}))
            .await,
    )
    .unwrap();
    let hit = found["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "mcp__fake__boom")
        .unwrap()
        .clone();
    assert!(
        hit["warning"].as_str().unwrap().contains("unreliable"),
        "{hit}"
    );
    // A server that cannot start is a transport failure.
    cfg.mcp.servers.get_mut("fake").unwrap().command = "/no/such/server".into();
    cfg.save(&paths).unwrap();
    daemon
        .handle(formless_protocol::Request::RestartMcpServer {
            name: "fake".into(),
        })
        .await
        .unwrap();
    daemon
        .call_tool_direct(&session, "mcp__fake__boom", json!({}))
        .await;
    let fails = store.recent_failures(&boom.id, 1).unwrap();
    assert_eq!(fails[0].1, "mcp-transport", "{fails:?}");
}

#[tokio::test]
async fn streamable_http_sse_answer_does_not_wait_for_stream_close() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        http::StatusCode,
        response::{
            sse::{Event, Sse},
            IntoResponse,
        },
        routing::post,
        Json, Router,
    };
    use futures_util::StreamExt;
    use std::convert::Infallible;

    let app = Router::new().route(
        "/mcp",
        post(|Json(msg): Json<Value>| async move {
            if msg.get("id").is_none() {
                return StatusCode::ACCEPTED.into_response();
            }
            if msg["method"] == "initialize" || msg["method"] == "tools/list" {
                return Json(answer(
                    &msg["id"],
                    msg["method"].as_str().unwrap(),
                    &msg["params"],
                ))
                .into_response();
            }
            let reply = if msg["method"] == "tools/call" {
                json!({"jsonrpc": "2.0", "id": msg["id"], "error": {"code":"invalid_token", "message":"expired"}})
            } else {
                json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"received": true}})
            };
            let stream = futures_util::stream::once(async move {
                Ok::<_, Infallible>(Event::default().event("message").data(reply.to_string()))
            })
            .chain(futures_util::stream::pending());
            Sse::new(stream).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        servers: [(
            "web".to_string(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        request_timeout_secs: 1,
        ..Default::default()
    };
    let manager = Manager::default();
    let paths = temp_paths("mcphttp-sse-open");
    let conn = manager.connection(&paths, &cfg, "web").await.unwrap();
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        conn.request("ping", json!({})),
    )
    .await
    .expect("MCP SSE answer is bounded")
    .unwrap();
    assert_eq!(reply, json!({"received": true}));
    let error = manager
        .call(&paths, &cfg, "web", "echo", json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "expired");
    assert!(manager.last_error_details("web").unwrap().auth_required);
    assert!(!conn.is_alive());
    manager.stop_all().await;
}

#[tokio::test]
async fn streamable_http_request_timeout_sends_cancellation() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let cancelled = Arc::new(AtomicBool::new(false));
    let app = Router::new().route(
        "/mcp",
        post({
            let cancelled = cancelled.clone();
            move |Json(msg): Json<Value>| {
                let cancelled = cancelled.clone();
                async move {
                    if msg.get("id").is_none() {
                        if msg["method"] == "notifications/cancelled" {
                            cancelled.store(true, Ordering::SeqCst);
                        }
                        return StatusCode::ACCEPTED.into_response();
                    }
                    if msg["method"] == "tools/call" {
                        return std::future::pending::<axum::response::Response>().await;
                    }
                    Json(answer(
                        &msg["id"],
                        msg["method"].as_str().unwrap(),
                        &msg["params"],
                    ))
                    .into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpCfg {
        request_timeout_secs: 1,
        servers: [(
            "web".into(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let paths = temp_paths("mcphttp-timeout");
    let manager = Manager::default();
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        manager.call(&paths, &cfg, "web", "echo", json!({})),
    )
    .await
    .expect("HTTP MCP call is bounded")
    .unwrap_err();
    assert!(
        error.is::<formless_core::mcp::RequestTimeout>(),
        "{error:#}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("HTTP transport receives notifications/cancelled");
}

#[tokio::test]
async fn expired_bearer_rechecks_rotation_and_address_under_the_server_lock() {
    let _env = credential_env::EnvGuard::isolated();
    use formless_core::auth::{delete_named_secret, refresh_file_lock, save_named_secret};
    use std::time::Duration;

    const ADDRESS: &str = "https://first.invalid/mcp";
    for replacement in [ADDRESS, "https://second.invalid/mcp"] {
        let paths = temp_paths("expiry-rotation");
        let save = |url: &str, access: &str, expiry: i64| {
            // No refresh token or token endpoint: this test never uses HTTP.
            save_named_secret(
                &paths,
                "mcp-oauth-fixture",
                &json!({
                    "server_url": url,
                    "tokens": {"access_token": access, "expires_at": expiry}
                }),
            )
            .unwrap();
        };
        save(ADDRESS, "expired", 0);
        let lock = refresh_file_lock(&paths, "mcp-fixture").await.unwrap();
        let pending = formless_core::mcp_auth::bearer(&paths, "fixture", ADDRESS);
        tokio::pin!(pending);
        // Poll once on this single-thread runtime. The original observation
        // is complete, but the detached worker has not taken the lock yet.
        assert!(futures_util::poll!(&mut pending).is_pending());
        save(replacement, "rotated", i64::MAX);
        drop(lock);
        let result = tokio::time::timeout(Duration::from_secs(3), pending)
            .await
            .expect("refresh worker finished");
        if replacement == ADDRESS {
            assert_eq!(result.unwrap().as_deref(), Some("rotated"));
        } else {
            assert!(result.unwrap_err().to_string().contains("was made for"));
        }
        assert!(delete_named_secret(&paths, "mcp-oauth-fixture").is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delayed_unauthorized_responses_share_one_rotating_refresh() {
    let _env = credential_env::EnvGuard::isolated();
    use axum::{
        extract::Form,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };
    use tokio::sync::{watch, Barrier};

    const CALLS: usize = 4;
    let old_requests = Arc::new(AtomicUsize::new(0));
    let all_old_sent = Arc::new(Barrier::new(CALLS));
    let (rotated_seen, receiver) = watch::channel(false);
    let refreshes = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/mcp", post(move |headers: HeaderMap, Json(message): Json<Value>| {
            let all_old_sent = all_old_sent.clone();
            let old_requests = old_requests.clone();
            let rotated_seen = rotated_seen.clone();
            let mut receiver = receiver.clone();
            async move {
                let method = message["method"].as_str().unwrap();
                if method == "ping" {
                    if headers["authorization"] == "Bearer old" {
                        let index = old_requests.fetch_add(1, Ordering::SeqCst);
                        all_old_sent.wait().await;
                        if index != 0 {
                            receiver.wait_for(|seen| *seen).await.unwrap();
                        }
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    assert_eq!(headers["authorization"], "Bearer fresh-1");
                    rotated_seen.send_replace(true);
                }
                if message.get("id").is_some() {
                    Json(answer(&message["id"], method, &message["params"])).into_response()
                } else {
                    StatusCode::ACCEPTED.into_response()
                }
            }
        }))
        .route("/token", post({
            let refreshes = refreshes.clone();
            move |Form(fields): Form<HashMap<String, String>>| {
                let index = refreshes.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(fields["refresh_token"], format!("rotating-{index}"));
                    Json(json!({"access_token":format!("fresh-{}", index+1),
                        "refresh_token":format!("rotating-{}", index+1),"token_type":"Bearer","expires_in":3600}))
                }
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{base}/mcp");
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let paths = temp_paths("concurrent-401");
    formless_core::auth::save_named_secret(&paths,"mcp-oauth-secure",&json!({
        "tokens":{"access_token":"old","refresh_token":"rotating-0","token_type":"Bearer"},
        "client_id":"fixture","token_url":format!("{base}/token"),"resource":url,"server_url":url,
    })).unwrap();
    let cfg = McpCfg {
        servers: [(
            "secure".into(),
            McpServerCfg {
                transport: "http".into(),
                url,
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let manager = Manager::default();
    let conn = manager.connection(&paths, &cfg, "secure").await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        futures_util::future::try_join_all((0..CALLS).map(|_| conn.request("ping", json!({})))),
    )
    .await
    .expect("all four stale challenges are handled")
    .unwrap();
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(
        formless_core::mcp_auth::refresh(&paths, "secure")
            .await
            .unwrap(),
        "fresh-2"
    );
    assert_eq!(refreshes.load(Ordering::SeqCst), 2);
    assert!(formless_core::auth::delete_named_secret(&paths, "mcp-oauth-secure").is_empty());
    server.abort();
}

/// A stored login must neither authenticate a repointed endpoint nor let
/// that endpoint select the old protected resource during a fresh login.
async fn check_moved_oauth_endpoint(paths: &Paths, cfg: &McpCfg) {
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let posts = Arc::new(AtomicUsize::new(0));
    let old_resource = cfg.servers["secure"].url.clone();
    let app = Router::new()
        .route(
            "/mcp",
            post({
                let posts = posts.clone();
                move |headers: HeaderMap, Json(message): Json<Value>| {
                    assert!(!headers.contains_key("authorization"));
                    if message["method"] == "initialize" {
                        posts.fetch_add(1, Ordering::SeqCst);
                    }
                    async { StatusCode::UNAUTHORIZED }
                }
            }),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(move || {
                let resource = old_resource.clone();
                async move { Json(json!({"resource":resource, "authorization_servers":[]})) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut moved = cfg.clone();
    moved.servers.get_mut("secure").unwrap().url = url;
    let error = Manager::default()
        .connection(paths, &moved, "secure")
        .await
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("formless mcp login secure"));
    let paths = paths.clone();
    let error = tokio::task::spawn_blocking(move || {
        formless_core::mcp_auth::login(&paths, "secure", &moved.servers["secure"], |_| {
            panic!("unexpected authorization flow")
        })
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(format!("{error:#}").contains("metadata audience differs"));
    assert_eq!(posts.load(Ordering::SeqCst), 2);
    task.abort();
}
