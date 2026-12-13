//! The shipped pipeline command against an owned foreground daemon and HTTP
//! fixture. Child-only environment overrides preserve HOME and real settings.
use formless_core::{Config, Paths, Store};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}
struct Owned(Option<Child>);
impl Drop for Owned {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}
struct Reply {
    text: String,
    usage: bool,
}
impl Reply {
    fn text(text: &str) -> Self {
        Self {
            text: text.into(),
            usage: true,
        }
    }
}
struct Provider {
    url: String,
    seen: Arc<Mutex<Vec<Value>>>,
    replies: Arc<Mutex<VecDeque<Reply>>>,
    failure: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
fn read_request(socket: &mut std::net::TcpStream, stop: &AtomicBool) -> Result<Value, String> {
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut bytes = Vec::new();
    let mut expected = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err("owned provider stopping".into());
        }
        if Instant::now() > deadline {
            return Err("private HTTP request exceeded ten seconds".into());
        }
        let mut chunk = [0u8; 4096];
        match socket.read(&mut chunk) {
            Ok(0) => return Err("private HTTP request ended early".into()),
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
        if bytes.len() > 2 * 1024 * 1024 {
            return Err("private HTTP request exceeded its bound".into());
        }
        if expected.is_none() {
            if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                let header =
                    std::str::from_utf8(&bytes[..index]).map_err(|_| "non-UTF8 HTTP headers")?;
                let length = header
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        (key.eq_ignore_ascii_case("content-length"))
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .ok_or("missing bounded Content-Length")?;
                if length > 2 * 1024 * 1024 {
                    return Err("private HTTP body exceeds bound".into());
                }
                expected = Some((index + 4, length));
            } else if bytes.len() > 16 * 1024 {
                return Err("private HTTP headers exceed bound".into());
            }
        }
        if let Some((offset, length)) = expected {
            if bytes.len() >= offset + length {
                return serde_json::from_slice(&bytes[offset..offset + length])
                    .map_err(|e| e.to_string());
            }
        }
    }
}
fn write_response(
    socket: &mut std::net::TcpStream,
    bytes: &[u8],
    stop: &AtomicBool,
) -> Result<(), String> {
    let mut offset = 0;
    let deadline = Instant::now() + Duration::from_secs(10);
    while offset < bytes.len() {
        if stop.load(Ordering::SeqCst) || Instant::now() > deadline {
            return Err("owned HTTP write stopped or exceeded deadline".into());
        }
        match socket.write(&bytes[offset..]) {
            Ok(0) => return Err("private HTTP response closed".into()),
            Ok(n) => offset += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2))
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}
impl Provider {
    fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(VecDeque::<Reply>::new()));
        let failure = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (observed, queue, failed, stopped) =
            (seen.clone(), replies.clone(), failure.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                let mut socket = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => {
                        *failed.lock().unwrap() = Some(e.to_string());
                        break;
                    }
                };
                let body = match read_request(&mut socket, &stopped) {
                    Ok(body) => body,
                    Err(e) => {
                        if !stopped.load(Ordering::SeqCst) {
                            *failed.lock().unwrap() = Some(e);
                        }
                        continue;
                    }
                };
                observed.lock().unwrap().push(body.clone());
                let reply = queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Reply::text("UNEXPECTED private request"));
                let usage = if reply.usage {
                    json!({"prompt_tokens":9,"completion_tokens":3,"cost":0.02})
                } else {
                    Value::Null
                };
                let (kind, text) = if body["stream"] == true {
                    let start = json!({"model":"model","choices":[{"index":0,"delta":{"content":reply.text},"finish_reason":null}]});
                    let end = json!({"model":"model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage});
                    (
                        "text/event-stream",
                        format!("data: {start}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
                    )
                } else {
                    ("application/json",json!({"model":"model","choices":[{"message":{"role":"assistant","content":reply.text},"finish_reason":"stop"}],"usage":usage}).to_string())
                };
                let response=format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",text.len());
                if let Err(e) = write_response(&mut socket, response.as_bytes(), &stopped) {
                    if !stopped.load(Ordering::SeqCst) {
                        *failed.lock().unwrap() = Some(e);
                    }
                }
            }
        });
        Self {
            url,
            seen,
            replies,
            failure,
            stop,
            thread: Some(thread),
        }
    }
    fn queue(&self, text: &str) {
        self.replies.lock().unwrap().push_back(Reply::text(text));
    }
    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
struct Fixture {
    root: PathBuf,
    paths: Paths,
    daemon: Option<Owned>,
    provider: Provider,
}
impl Fixture {
    fn new() -> Self {
        #[cfg(unix)]
        let base = PathBuf::from("/tmp");
        #[cfg(not(unix))]
        let base = std::env::temp_dir();
        let root = base.join(format!("f634-{}", unique()));
        std::fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let paths = Paths {
            data_dir: root.join("d/p"),
            config_dir: root.join("c/p"),
            profile: "p".into(),
        };
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let provider = Provider::new();
        let mut cfg = Config::default();
        cfg.provider.base_url = provider.url.clone();
        cfg.provider.model = "model".into();
        cfg.provider.max_retries = 0;
        cfg.provider.tool_use_nudge = false;
        cfg.provider
            .model_context_tokens
            .insert("model".into(), 100_000);
        cfg.provider.prices.insert(
            "model".into(),
            formless_core::config::ModelPrice {
                input: 1.0,
                output: 1.0,
                ..Default::default()
            },
        );
        cfg.limits.run_usd = Some(0.001);
        cfg.naming.enabled = false;
        cfg.skills.auto_create = false;
        cfg.tools.approval_summaries = false;
        cfg.save(&paths).unwrap();
        Self {
            root,
            paths,
            daemon: None,
            provider,
        }
    }
    fn command(&self, args: &[&str]) -> Command {
        self.command_profile("p", args)
    }
    fn command_profile(&self, profile: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_formless"));
        for (key, _) in std::env::vars_os() {
            let value = key.to_string_lossy().to_ascii_uppercase();
            if value.starts_with("FORMLESS_")
                || value.contains("API_KEY")
                || value.contains("OAUTH")
            {
                command.env_remove(key);
            }
        }
        command
            .args(["--profile", profile])
            .args(args)
            .current_dir(&self.root)
            .env("FORMLESS_DATA_DIR", self.root.join("d"))
            .env("FORMLESS_CONFIG_DIR", self.root.join("c"))
            .env("FORMLESS_API_KEY", "private-pipeline-cli-dummy")
            .env("FORMLESS_SECURE", "1")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("RUST_LOG", "error")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
    fn start(&mut self) {
        self.start_with_env(&[]);
    }
    fn start_with_env(&mut self, overrides: &[(&str, &str)]) {
        self.start_profile_with_env("p", overrides);
    }
    fn start_profile_with_env(&mut self, profile: &str, overrides: &[(&str, &str)]) {
        let stderr = std::fs::File::create(self.root.join("daemon.stderr")).unwrap();
        let mut command = self.command_profile(profile, &["daemon", "serve", "--stay"]);
        command.envs(overrides.iter().copied());
        command.stdout(Stdio::null()).stderr(stderr);
        self.daemon = Some(Owned(Some(command.spawn().unwrap())));
        let paths = Paths {
            data_dir: self.root.join("d").join(profile),
            config_dir: self.root.join("c").join(profile),
            profile: profile.into(),
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while !formless_core::daemon::daemon_reachable(&paths) {
            let child = self.daemon.as_mut().unwrap().0.as_mut().unwrap();
            assert!(
                child.try_wait().unwrap().is_none(),
                "private pipeline daemon exited: {}",
                std::fs::read_to_string(self.root.join("daemon.stderr")).unwrap_or_default()
            );
            assert!(
                Instant::now() < deadline,
                "private pipeline daemon did not become ready"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Output {
        self.run_profile("p", args, stdin)
    }
    fn run_profile(&self, profile: &str, args: &[&str], stdin: Option<&[u8]>) -> Output {
        self.run_profile_env(profile, args, stdin, &[])
    }
    fn run_profile_env(
        &self,
        profile: &str,
        args: &[&str],
        stdin: Option<&[u8]>,
        overrides: &[(&str, &str)],
    ) -> Output {
        let mut command = self.command_profile(profile, args);
        command.envs(overrides.iter().copied());
        if stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut owned = Owned(Some(command.spawn().unwrap()));
        let stdout = owned.0.as_mut().unwrap().stdout.take().unwrap();
        let stderr = owned.0.as_mut().unwrap().stderr.take().unwrap();
        fn drain(mut input: impl Read, limit: usize) -> Vec<u8> {
            let mut result = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = input.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                if result.len() < limit {
                    result.extend_from_slice(&chunk[..n.min(limit - result.len())]);
                }
            }
            result
        }
        let out = std::thread::spawn(move || drain(stdout, 9 * 1024 * 1024));
        let err = std::thread::spawn(move || drain(stderr, 128 * 1024));
        let write_error = stdin.and_then(|bytes| {
            owned
                .0
                .as_mut()
                .unwrap()
                .stdin
                .take()
                .unwrap()
                .write_all(bytes)
                .err()
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = owned.0.as_mut().unwrap().try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                owned.0.as_mut().unwrap().kill().unwrap();
                owned.0.as_mut().unwrap().wait().unwrap();
                let captured_out = out.join().unwrap();
                let captured_err = err.join().unwrap();
                panic!(
                    "owned pipeline CLI exceeded twenty seconds: stdout={} stderr={}",
                    String::from_utf8_lossy(&captured_out),
                    String::from_utf8_lossy(&captured_err)
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let result = Output {
            status,
            stdout: out.join().unwrap(),
            stderr: err.join().unwrap(),
        };
        if result.status.success() {
            assert!(
                write_error.is_none(),
                "successful CLI failed to consume provided input"
            );
        }
        result
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.daemon.take());
        self.provider.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn job_times_cli_reports_rejections_and_future_enable_without_firing() {
    let mut f = Fixture::new();
    f.start();
    for (prompt, at, expected) in [
        ("past", "2020-01-01T03:00:00Z", "future"),
        ("zero", "in 0m", "future"),
        ("overflow", "in 9999999999d", "366 days"),
        ("  \t", "in 1h", "prompt required"),
    ] {
        let output = f.run(&["jobs", "add", prompt, "--at", at], None);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "accepted {at}");
        assert!(error.contains(expected), "{error}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("scheduled"));
    }
    let store = Store::open(&f.paths.db_file()).unwrap();
    assert!(store.list_jobs().unwrap().is_empty());
    let pending = store
        .create_job(
            "pending",
            None,
            Some("0 3 * * *"),
            "2020-01-01T03:00:00Z",
            false,
            "agent",
        )
        .unwrap();
    let output = f.run(&["jobs", "enable", &pending.id], None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let enabled = store.get_job(&pending.id).unwrap().unwrap();
    assert!(enabled.enabled && enabled.approved);
    assert!(
        chrono::DateTime::parse_from_rfc3339(enabled.next_run.as_deref().unwrap()).unwrap()
            > chrono::Utc::now()
    );

    let expired = store
        .create_job("expired", None, None, "2020-01-01T03:00:00Z", false, "user")
        .unwrap();
    let output = f.run(&["jobs", "enable", &expired.id], None);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("expired") && error.contains("jobs run"),
        "{error}"
    );
    assert!(!store.get_job(&expired.id).unwrap().unwrap().enabled);
    let valid = f.run(&["jobs", "add", "future", "--at", "in 1h"], None);
    assert!(
        valid.status.success(),
        "{}",
        String::from_utf8_lossy(&valid.stderr)
    );
    assert!(String::from_utf8_lossy(&valid.stdout).contains("scheduled"));
    assert_eq!(f.provider.count(), 0, "admission must not fire any prompt");
}

#[test]
fn config_set_reports_daemon_overrides_independently_of_client_environment() {
    let mut f = Fixture::new();
    f.start_with_env(&[
        ("FORMLESS_MODEL", " daemon-model "),
        ("FORMLESS_IDLE_GRACE_SECS", "600"),
    ]);
    for (key, saved, source, effective) in [
        (
            "provider.model",
            "saved-model",
            "FORMLESS_MODEL",
            "daemon-model",
        ),
        (
            "daemon.idle_grace_secs",
            "42",
            "FORMLESS_IDLE_GRACE_SECS",
            "600",
        ),
    ] {
        let r = f.run(&["config", "set", key, saved], None);
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        let text = String::from_utf8(r.stdout).unwrap();
        for expected in ["saved", saved, source, effective, "environment override"] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        let r = f.run(&["config", "get", key], None);
        assert!(r.status.success());
        assert_eq!(String::from_utf8(r.stdout).unwrap().trim(), saved);
    }
    // A client-only override must not be presented as the daemon's source.
    let mut other = Fixture::new();
    other.start();
    let r = other.run_profile_env(
        "p",
        &["config", "set", "provider.model", "new-file-model"],
        None,
        &[("FORMLESS_MODEL", "client-only")],
    );
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let text = String::from_utf8(r.stdout).unwrap();
    assert!(!text.contains("environment override"), "{text}");
    assert!(!text.contains("client-only"), "{text}");
    assert_eq!(
        Config::load_file_only(&other.paths).unwrap().provider.model,
        "new-file-model"
    );
    let invalid = other.run_profile_env(
        "p",
        &["config", "get", "daemon.idle_grace_secs"],
        None,
        &[("FORMLESS_IDLE_GRACE_SECS", "60s")],
    );
    assert!(!invalid.status.success());
    let error = String::from_utf8(invalid.stderr).unwrap();
    assert!(
        error.contains("FORMLESS_IDLE_GRACE_SECS")
            && error.contains("nonnegative whole number of seconds"),
        "{error}"
    );
    for fixture in [&f, &other] {
        assert!(fixture.provider.seen.lock().unwrap().is_empty());
        assert!(fixture.provider.failure.lock().unwrap().is_none());
    }
}

#[test]
fn config_maps_merge_read_delete_and_explicitly_replace() {
    let mut f = Fixture::new();
    f.start();
    let set = |key: &str, value: &str, replace: bool| {
        let mut args = vec!["config", "set", key, value];
        if replace {
            args.push("--replace");
        }
        let result = f.run(&args, None);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    let get = |key: &str| -> Value {
        let result = f.run(&["config", "get", key], None);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice(&result.stdout).unwrap()
    };
    set(
        "provider.prices",
        r#"{"claude-sonnet-4.5":{"input":2,"output":3}}"#,
        false,
    );
    let prices = get("provider.prices");
    assert_eq!(prices["model"]["input"], 1.0);
    assert_eq!(prices["claude-sonnet-4.5"]["input"], 2.0);
    assert_eq!(get("provider.prices.claude-sonnet-4.5")["output"], 3.0);
    set(
        "provider.model_context_tokens",
        r#"{"vendor/qwen2.5":2000}"#,
        false,
    );
    assert_eq!(
        get("provider.model_context_tokens"),
        json!({"model":100000,"vendor/qwen2.5":2000})
    );
    set("provider.model_context_tokens.model", "null", false);
    assert_eq!(
        get("provider.model_context_tokens"),
        json!({"vendor/qwen2.5":2000})
    );
    assert_eq!(get("provider.model_context_tokens.vendor/qwen2.5"), 2000);
    set(
        "provider.model_context_tokens",
        r#"{"vendor/qwen2.5":null}"#,
        false,
    );
    assert_eq!(get("provider.model_context_tokens"), json!({}));
    set(
        "provider.prices",
        r#"{"sole":{"input":5,"output":6}}"#,
        true,
    );
    assert_eq!(get("provider.prices").as_object().unwrap().len(), 1);
    assert_eq!(get("provider.prices")["sole"]["input"], 5.0);
    set("provider.prices", "{}", true);
    assert_eq!(get("provider.prices"), json!({}));
    let rejected = f.run(&["config", "set", "provider.prices", "null"], None);
    assert!(!rejected.status.success());
    assert_eq!(get("provider.prices"), json!({}));
    assert!(f.provider.seen.lock().unwrap().is_empty());
    assert!(f.provider.failure.lock().unwrap().is_none());
}

#[test]
fn unconfigured_run_names_the_profile_and_offers_saved_setup_elsewhere() {
    let f = Fixture::new(); // Only profile p has saved configuration.
    let before = std::fs::read(f.paths.config_file()).unwrap();
    for active in ["default", "scratch"] {
        let run = f.run_profile(
            active,
            &["run", "task", "--output", "json", "--quiet"],
            None,
        );
        assert_eq!(
            run.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(run.stdout.is_empty());
        let message = String::from_utf8(run.stderr).unwrap();
        assert!(
            message.contains(&format!("Profile '{active}'")),
            "{message}"
        );
        assert!(
            message.contains(&formless_core::profile_setup::setup_command(active))
                && message.contains("Open it with `formless --profile p`.")
                && message.contains("formless profiles list"),
            "{message}"
        );
        for variable in ["FORMLESS_BASE_URL", "FORMLESS_MODEL", "FORMLESS_API_KEY"] {
            assert!(message.contains(variable), "{message}");
        }
    }
    assert_eq!(
        f.provider.count(),
        0,
        "alternate configuration is inspected, never probed"
    );
    assert!(!formless_core::daemon::daemon_reachable(&f.paths));
    assert_eq!(std::fs::read(f.paths.config_file()).unwrap(), before);
}

#[test]
fn plain_and_chat_refuse_missing_setup_with_nonzero_status_and_accessible_guidance() {
    let f = Fixture::new();
    for args in [&["--plain"][..], &["chat"][..]] {
        let output = f.run_profile("scratch", args, None);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(
            message.contains("formless --profile scratch setup"),
            "{message}"
        );
        for variable in ["FORMLESS_BASE_URL", "FORMLESS_MODEL", "FORMLESS_API_KEY"] {
            assert!(message.contains(variable), "{message}");
        }
    }

    let paths = Paths {
        data_dir: f.root.join("d/scratch"),
        config_dir: f.root.join("c/scratch"),
        profile: "scratch".into(),
    };
    let mut cfg = formless_core::Config::load_file_only(&paths).unwrap();
    cfg.tui.screen_reader = true;
    cfg.save(&paths).unwrap();
    let output = f.run_profile("scratch", &[], None);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(
        message.contains("formless --profile scratch setup"),
        "{message}"
    );
    for variable in ["FORMLESS_BASE_URL", "FORMLESS_MODEL", "FORMLESS_API_KEY"] {
        assert!(message.contains(variable), "{message}");
    }
}

#[test]
fn documented_environment_variables_run_headless_without_saved_setup() {
    let mut f = Fixture::new();
    let base_url = f.provider.url.to_string();
    let environment = [
        ("FORMLESS_BASE_URL", base_url.as_str()),
        ("FORMLESS_MODEL", "model"),
        ("FORMLESS_API_KEY", "private-environment-run-key"),
    ];
    let paths = Paths {
        data_dir: f.root.join("d/scratch"),
        config_dir: f.root.join("c/scratch"),
        profile: "scratch".into(),
    };
    assert!(!paths.config_file().exists());
    f.provider.queue("environment configured answer");
    f.start_profile_with_env("scratch", &environment);
    let output = f.run_profile_env(
        "scratch",
        &["run", "task", "--output", "final", "--quiet"],
        None,
        &environment,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("environment configured answer"));
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("formless setup"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        f.provider.count() > 0,
        "Run did not contact the configured endpoint"
    );
}

#[test]
fn shipped_plain_chat_persists_only_the_offered_folder_grant() {
    check_plain_chat_approval("y folder", true);
}

#[test]
fn shipped_plain_chat_persists_a_tool_denial_and_reports_it() {
    check_plain_chat_approval("always deny", false);
}

fn check_plain_chat_approval(answer: &str, approved: bool) {
    use formless_protocol::Request;
    use formless_runtime::Capabilities;
    use formless_tui::client::DaemonClient;
    use std::io::{BufRead, BufReader};

    let mut f = Fixture::new();
    let folder = f.root.join("notes");
    std::fs::create_dir(&folder).unwrap();
    let file = folder.join("one.txt");
    std::fs::write(&file, "fixture").unwrap();
    let store = Store::open(&f.paths.db_file()).unwrap();
    let session = store
        .create_session(Some("Plain approval fixture".into()))
        .unwrap()
        .id;
    let spec = format!("fs:write:{}", file.canonicalize().unwrap().display());
    let (tool, _) = store
        .create_tool_version(
            "plain_scope",
            "Write fixture",
            "{}",
            "{}",
            "function run(){return {};}",
            &Capabilities::parse(std::slice::from_ref(&spec)).unwrap(),
            32,
            "user",
        )
        .unwrap();
    drop(store);
    f.start();
    let mut command = f.command(&["chat", "--session", &session]);
    command.stdin(Stdio::piped());
    let mut child = Owned(Some(command.spawn().unwrap()));
    let child_process = child.0.as_mut().unwrap();
    let mut input = child_process.stdin.take().unwrap();
    let output = child_process.stdout.take().unwrap();
    let (lines_tx, lines_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });
    let wait_for = |needle: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let line = lines_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("waiting for {needle}: {error}"));
            if line.contains(needle) {
                break line;
            }
        }
    };
    wait_for("Formless, chat.");
    let (client, events) = DaemonClient::connect(&f.paths).unwrap();
    let response = |request: u64| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let formless_protocol::ServerMessage::Response {
                id, error, result, ..
            } = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                if id == request {
                    assert!(error.is_none(), "{error:?}");
                    break result.expect("daemon response");
                }
            }
        }
    };
    // The first round trip also makes sure chat is subscribed before the Tool call.
    let check_report = |input: &mut std::process::ChildStdin, expected_denials: u64| {
        let status = response(client.send(Request::SecurityStatus));
        assert_eq!(status["denials"], expected_denials);
        writeln!(input, "/security").unwrap();
        for line in formless_protocol::security_report(&status).lines() {
            assert_eq!(wait_for(line), line);
        }
    };
    check_report(&mut input, 0);
    let request = client.send(Request::RunTool {
        id: tool.id.clone(),
        input: json!({}),
        session_id: session,
    });
    wait_for("offers folder scope");
    writeln!(input, "{answer}").unwrap();
    let result = response(request);
    assert_eq!(result["ok"], approved, "{result}");
    wait_for(if approved { "Approved." } else { "Denied." });
    let store = Store::open(&f.paths.db_file()).unwrap();
    let grant = store.get_approval(&tool.id).unwrap();
    let denials = store.list_denials().unwrap();
    if approved {
        assert!(denials.is_empty());
        assert_eq!(
            grant.unwrap().0.to_specs(),
            [format!(
                "fs:write:{}",
                folder.canonicalize().unwrap().display()
            )]
        );
    } else {
        assert!(grant.is_none());
        assert_eq!(denials.len(), 1);
        assert_eq!(denials[0].capability, spec);
        assert_eq!(denials[0].tool_name, "plain_scope");
        assert_eq!(
            store
                .list_audit(Some("tool.deny_always"), None, 10)
                .unwrap()
                .len(),
            1
        );
    }
    drop(store);
    check_report(&mut input, u64::from(!approved));
    writeln!(input, "/quit").unwrap();
}

#[test]
fn shipped_plain_templates_expand_literally_and_help_reports_local_diagnostics() {
    let mut f = Fixture::new();
    let project = f.root.join("template-project");
    let local = project.join(".formless/commands");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::create_dir_all(f.paths.config_dir.join("commands")).unwrap();
    std::fs::write(
        f.paths.config_dir.join("commands/workflow.md"),
        "---\ndescription: My review template\n---\nReview $ARGUMENTS",
    )
    .unwrap();
    std::fs::write(
        local.join("workflow.md"),
        "---\ndescription: Project review template\n---\nReview $ARGUMENTS",
    )
    .unwrap();
    std::fs::write(
        local.join("literal.md"),
        "---\ndescription: Literal slash body\n---\n/quit\nreview\u{001b}\rtext",
    )
    .unwrap();
    std::fs::write(local.join("quit.md"), "Never shadow the builtin").unwrap();
    std::fs::write(local.join("broken.md"), "---\ndescription: not closed").unwrap();
    let store = Store::open(&f.paths.db_file()).unwrap();
    let session = store
        .create_session(Some("Plain template fixture".into()))
        .unwrap()
        .id;
    store
        .set_session_cwd(&session, Some(project.to_str().unwrap()))
        .unwrap();
    drop(store);
    f.start();
    let mut command = f.command(&["chat", "--session", &session]);
    command.stdin(Stdio::piped()).stderr(Stdio::null());
    let mut child = Owned(Some(command.spawn().unwrap()));
    let mut input = child.0.as_mut().unwrap().stdin.take().unwrap();
    let mut stdout = child.0.as_mut().unwrap().stdout.take().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let output = captured.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0; 4096];
        loop {
            let n = stdout.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            let mut output = output.lock().unwrap();
            assert!(output.len() + n <= 1024 * 1024, "owned plain output limit");
            output.extend_from_slice(&buf[..n]);
        }
    });
    let wait_for = |needle: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
            if text.contains(needle) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "plain output missing {needle}: {text}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait_for("Formless, chat.");
    input.write_all(b"/help\n/help\n").unwrap();
    let help = wait_for("Shadowed /workflow");
    assert!(
        help.contains("Yours")
            && help.contains("My review template")
            && help.contains("Shadowed /workflow"),
        "{help}"
    );
    input.write_all(b"/notpresent\n/broken x\n").unwrap();
    let errors = wait_for("/broken isn't loaded:");
    assert!(errors.contains("/notpresent is not a command here"));
    assert!(errors.contains("broken.md") && errors.contains("frontmatter"));
    assert_eq!(
        errors
            .lines()
            .filter(|line| line.starts_with("Command template ") && line.contains("broken.md"))
            .count(),
        1
    );
    assert_eq!(
        f.provider.count(),
        0,
        "help/errors are local and never sent to a model"
    );
    input.write_all(b"/literal\n").unwrap();
    wait_for("Send this project command? [y/N]");
    assert_eq!(f.provider.count(), 0);
    input.write_all(b"n\n").unwrap();
    for (line, response) in [
        ("/workflow Alpha  Beta\n", "REVIEW-DELIVERED"),
        ("/literal\nyes\n", "LITERAL-DELIVERED"),
        ("//quit\n", "ESCAPED-DELIVERED"),
    ] {
        f.provider.queue(response);
        input.write_all(line.as_bytes()).unwrap();
        wait_for(response);
        // Do not let the next invocation steer a still-finishing prior Run.
        let wanted = f.provider.count();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
            if text.matches("Run completed.").count() >= wanted {
                break;
            }
            assert!(Instant::now() < deadline, "plain Run completion: {text}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    input.write_all(b"/quit\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.as_mut().unwrap().try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "builtin Quit must win over the local template"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    reader.join().unwrap();
    assert_eq!(f.provider.count(), 3);
    let messages = Store::open(&f.paths.db_file())
        .unwrap()
        .list_messages(&session)
        .unwrap();
    let users: Vec<_> = messages
        .iter()
        .filter(|message| message.role == "user")
        .map(|message| message.content.as_str())
        .collect();
    let preview = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(preview.contains("Project command draft:\n/quit\nreview\\u{1b}\\rtext"));
    assert_eq!(
        users,
        ["Review Alpha  Beta", "/quit\nreview\u{001b}\rtext", "/quit"]
    );
}

#[test]
fn shipped_pipeline_validates_repairs_once_keeps_stdout_clean_and_never_persists_run_instructions()
{
    let mut f = Fixture::new();
    let st = Store::open(&f.paths.db_file()).unwrap();
    let session = st.create_session(Some("pipeline".into())).unwrap().id;
    drop(st);
    let schema = f.root.join("schema.json");
    std::fs::write(&schema,br#"{"type":"object","required":["n"],"properties":{"n":{"type":"integer"}},"additionalProperties":false}"#).unwrap();
    let destination = f.root.join("answer.json");
    std::fs::write(&destination, b"old destination").unwrap();
    let old_cfg = std::fs::read(f.paths.config_file()).unwrap();
    f.start();
    f.provider.queue("INVALID-FIRST");
    f.provider.queue(r#"{"n":2}"#);
    let out = f.run(
        &[
            "run",
            "task",
            "--session",
            &session,
            "--schema",
            schema.to_str().unwrap(),
            "--system",
            "private Run-only ไทย marker",
            "--max-usd",
            "0.10",
            "--output",
            "final",
            "--output-file",
            destination.to_str().unwrap(),
            "--quiet",
        ],
        None,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert_eq!(std::fs::read(&destination).unwrap(), b"{\"n\":2}\n");
    assert_eq!(f.provider.count(), 2);
    let st = Store::open(&f.paths.db_file()).unwrap();
    assert!(st
        .get_session(&session)
        .unwrap()
        .unwrap()
        .instructions
        .is_none());
    assert!(!st
        .session_system_prompt(&session)
        .unwrap()
        .unwrap()
        .contains("private Run-only"));
    assert!(!st
        .list_messages(&session)
        .unwrap()
        .iter()
        .any(|m| m.content.contains("private Run-only") || m.content.contains("INVALID-FIRST")));
    drop(st);
    assert_eq!(std::fs::read(f.paths.config_file()).unwrap(), old_cfg);
    let before = std::fs::read(&destination).unwrap();
    for mode in ["final", "json"] {
        f.provider.queue("INVALID-SECOND");
        f.provider.queue(r#"{"n":"bad"}"#);
        let out = f.run(
            &[
                "run",
                "task",
                "--session",
                &session,
                "--schema",
                schema.to_str().unwrap(),
                "--max-usd",
                "0.10",
                "--output",
                mode,
                "--output-file",
                destination.to_str().unwrap(),
                "--quiet",
            ],
            None,
        );
        assert_eq!(
            out.status.code(),
            Some(3),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        assert_eq!(std::fs::read(&destination).unwrap(), before);
        assert!(!String::from_utf8_lossy(&out.stderr).contains("INVALID-SECOND"));
    }
    assert_eq!(f.provider.count(), 6);
    for mode in ["final", "json"] {
        f.provider.queue("INVALID-STDOUT");
        f.provider.queue(r#"{"n":"bad"}"#);
        let out = f.run(
            &[
                "run",
                "task",
                "--session",
                &session,
                "--schema",
                schema.to_str().unwrap(),
                "--max-usd",
                "0.10",
                "--output",
                mode,
                "--quiet",
            ],
            None,
        );
        assert_eq!(
            out.status.code(),
            Some(3),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!String::from_utf8_lossy(&out.stdout).contains("INVALID-STDOUT"));
        if mode == "final" {
            assert!(out.stdout.is_empty());
        } else {
            let value: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(value["status"], "schema_mismatch");
            assert!(value["answer"].is_null());
            assert!(value["result"].is_null());
        }
    }
    assert_eq!(f.provider.count(), 10);
    let out = f.run(
        &[
            "run",
            "task",
            "--session",
            &session,
            "--max-usd",
            "0",
            "--output",
            "final",
            "--output-file",
            destination.to_str().unwrap(),
            "--quiet",
        ],
        None,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert_eq!(f.provider.count(), 10);
    assert_eq!(std::fs::read(&destination).unwrap(), before);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("observed spend:"));
    assert!(err.contains("$0.000000"));
    let out = f.run(&["run", "-", "--schema", "-", "--max-usd", "1"], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert_eq!(f.provider.count(), 10);
    f.provider.queue(r#"{"n":3}"#);
    let schema_bytes = std::fs::read(&schema).unwrap();
    let out = f.run(
        &[
            "run",
            "task",
            "--session",
            &session,
            "--schema",
            "-",
            "--max-usd",
            "0.10",
            "--output",
            "final",
            "--quiet",
        ],
        Some(&schema_bytes),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"{\"n\":3}\n");
    assert_eq!(f.provider.count(), 11);
    let st = Store::open(&f.paths.db_file()).unwrap();
    assert!(st.pending_attachments(&session).unwrap().is_empty());
    assert!(!st
        .list_messages(&session)
        .unwrap()
        .iter()
        .any(|m| m.content.contains("INVALID-STDOUT")));
    drop(st);
    let failure = f.provider.failure.lock().unwrap().clone();
    assert!(failure.is_none(), "{failure:?}");
    assert!(
        f.provider.replies.lock().unwrap().is_empty(),
        "every queued response was used exactly once"
    );
}

#[test]
fn shipped_schema_json_result_is_structured_on_stdout_and_in_output_files() {
    let mut f = Fixture::new();
    let store = Store::open(&f.paths.db_file()).unwrap();
    let session = store
        .create_session(Some("structured result".into()))
        .unwrap()
        .id;
    drop(store);
    let schema = f.root.join("bom-schema.json");
    let schema_bytes = [b"\xef\xbb\xbf".as_slice(), br#"{"type":"object","required":["n"],"properties":{"n":{"type":"integer"}},"additionalProperties":false}"#].concat();
    std::fs::write(&schema, &schema_bytes).unwrap();
    let destination = f.root.join("structured-result.json");
    f.start();
    let answer = " {\"n\":2} ";
    for from_stdin in [false, true] {
        for to_file in [false, true] {
            f.provider.queue(answer);
            let mut args = vec![
                "run",
                "task",
                "--session",
                &session,
                "--schema",
                if from_stdin {
                    "-"
                } else {
                    schema.to_str().unwrap()
                },
                "--max-usd",
                "0.10",
                "--output",
                "json",
                "--quiet",
            ];
            if to_file {
                std::fs::write(&destination, b"previous output").unwrap();
                args.extend(["--output-file", destination.to_str().unwrap()]);
            }
            let out = f.run(&args, from_stdin.then_some(schema_bytes.as_slice()));
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let bytes = if to_file {
                assert!(out.stdout.is_empty());
                std::fs::read(&destination).unwrap()
            } else {
                out.stdout
            };
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["session_id"], session);
            assert_eq!(value["status"], "completed");
            assert_eq!(
                value["answer"], answer,
                "existing answer text remains compatible"
            );
            assert_eq!(value["result"], json!({"n":2}));
            assert!(value["result"].is_object());
            assert!(value["error"].is_null());
        }
    }
    // JSON-looking free text is not a schema-validated result.
    f.provider.queue(answer);
    let out = f.run(
        &[
            "run",
            "task",
            "--session",
            &session,
            "--max-usd",
            "0.10",
            "--output",
            "json",
            "--quiet",
        ],
        None,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["answer"], answer);
    assert!(value.get("result").unwrap().is_null());
    assert_eq!(f.provider.count(), 5);
    assert!(Store::open(&f.paths.db_file())
        .unwrap()
        .pending_attachments(&session)
        .unwrap()
        .is_empty());
}

#[test]
fn shipped_pipeline_model_override_never_auto_probes_or_changes_the_session() {
    let mut f = Fixture::new();
    let mut cfg = Config::load(&f.paths).unwrap();
    cfg.provider.auto_test_models = true;
    cfg.provider.aliases.insert("pick".into(), "model".into());
    cfg.provider
        .aliases
        .insert("model".into(), "wrong-second-resolution".into());
    cfg.save(&f.paths).unwrap();
    let old_cfg = std::fs::read(f.paths.config_file()).unwrap();
    let st = Store::open(&f.paths.db_file()).unwrap();
    let session = st.create_session(Some("model override".into())).unwrap().id;
    st.set_session_model(&session, Some("standing-model".into()), Some("high".into()))
        .unwrap();
    drop(st);
    f.start();
    let zero = f.run(
        &[
            "run",
            "task",
            "--session",
            &session,
            "--model",
            "pick",
            "--effort",
            "low",
            "--max-usd",
            "0",
            "--output",
            "final",
            "--quiet",
        ],
        None,
    );
    assert_eq!(
        zero.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&zero.stderr)
    );
    assert!(zero.stdout.is_empty());
    assert_eq!(
        f.provider.count(),
        0,
        "neither selecting nor restoring a model can bypass the zero Run cap"
    );
    assert!(String::from_utf8_lossy(&zero.stderr).contains("$0.000000"));
    f.provider.queue("explicit answer");
    let positive = f.run(
        &[
            "run",
            "task",
            "--session",
            &session,
            "--model",
            "pick",
            "--effort",
            "low",
            "--max-usd",
            "0.10",
            "--output",
            "final",
            "--quiet",
        ],
        None,
    );
    assert!(
        positive.status.success(),
        "{}",
        String::from_utf8_lossy(&positive.stderr)
    );
    assert_eq!(positive.stdout, b"explicit answer\n");
    let seen = f.provider.seen.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        1,
        "only the positive Run dispatches, without probe or restore requests"
    );
    assert_eq!(
        seen[0]["model"], "wrong-second-resolution",
        "the admitted resolved alias is not resolved a second time"
    );
    assert_eq!(seen[0]["reasoning_effort"], "low");
    let st = Store::open(&f.paths.db_file()).unwrap();
    let current = st.get_session(&session).unwrap().unwrap();
    assert_eq!(current.model.as_deref(), Some("standing-model"));
    assert_eq!(current.reasoning_effort.as_deref(), Some("high"));
    let forecasts = st.recorded_forecasts().unwrap();
    assert_eq!(forecasts.len(), 2);
    for (_, quote) in forecasts {
        assert_eq!(quote.basis.model, "wrong-second-resolution");
        assert_eq!(quote.basis.reasoning_effort.as_deref(), Some("low"));
    }
    assert_eq!(std::fs::read(f.paths.config_file()).unwrap(), old_cfg);
    assert!(f.provider.replies.lock().unwrap().is_empty());
    assert!(f.provider.failure.lock().unwrap().is_none());
}
