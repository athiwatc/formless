use formless_core::{Config, Paths};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct Fixture {
    root: PathBuf,
    paths: Paths,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "formless-relay-preflight-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let paths = Paths::from_dirs(root.join("data/p"), root.join("config/p")).unwrap();
        Self { root, paths }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_formless"));
        command.env_clear();
        for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .args(["--profile", "p"])
            .args(args)
            .env("FORMLESS_DATA_DIR", self.root.join("data"))
            .env("FORMLESS_CONFIG_DIR", self.root.join("config"))
            .env("RUST_LOG", "error")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn store_fixture_secret(paths: &Paths) {
    let file = paths.relay_secret_file();
    std::fs::write(&file, "synthetic-pairing-secret").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn health_fixture(status: &str, body: &'static str) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let status = status.to_string();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let request = read_request(&mut stream);
        assert!(request.starts_with(b"GET /health "), "{request:?}");
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    });
    (format!("ws://{address}"), handle)
}

fn delayed_health_fixture() -> (
    String,
    mpsc::Receiver<()>,
    mpsc::Sender<()>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let (request_seen, request_received) = mpsc::channel();
    let (release_response, response_released) = mpsc::channel();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request = read_request(&mut stream);
        assert!(request.starts_with(b"GET /health "), "{request:?}");
        request_seen.send(()).unwrap();
        response_released
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let body = r#"{"ok":true,"service":"formless-relay","version":2,"mux":1,"push":"off"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    });
    (
        format!("ws://{address}"),
        request_received,
        release_response,
        handle,
    )
}

fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut byte = [0u8; 1];
    while request.len() < 8192 && !request.ends_with(b"\r\n\r\n") {
        let count = stream.read(&mut byte).unwrap();
        if count == 0 {
            break;
        }
        request.push(byte[0]);
    }
    request
}

#[test]
fn failed_explicit_preflight_with_rotate_preserves_config_and_pairing_secret() {
    let fixture = Fixture::new();
    let mut config = Config::default();
    config.relay.enabled = true;
    config.relay.url = "wss://configured.example".into();
    config.save(&fixture.paths).unwrap();
    store_fixture_secret(&fixture.paths);
    let config_before = std::fs::read(fixture.paths.config_file()).unwrap();
    let secret_before = std::fs::read(fixture.paths.relay_secret_file()).unwrap();
    let (url, health) = health_fixture("503 Service Unavailable", r#"{"ok":false}"#);

    let output = fixture.run(&["relay", "enable", "--url", &url, "--rotate"]);
    health.join().unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("relay preflight failed"));
    assert_eq!(
        std::fs::read(fixture.paths.config_file()).unwrap(),
        config_before
    );
    assert_eq!(
        std::fs::read(fixture.paths.relay_secret_file()).unwrap(),
        secret_before
    );
}

#[test]
fn successful_off_preflight_warns_and_saves_the_requested_url() {
    let fixture = Fixture::new();
    let mut config = Config::default();
    config.relay.url = "wss://configured.example".into();
    config.save(&fixture.paths).unwrap();
    store_fixture_secret(&fixture.paths);
    let secret_before = std::fs::read(fixture.paths.relay_secret_file()).unwrap();
    let (url, health) = health_fixture(
        "200 OK",
        r#"{"ok":true,"service":"formless-relay","version":2,"mux":1,"push":"off"}"#,
    );

    let output = fixture.run(&["relay", "enable", "--url", &url]);
    health.join().unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("warning: relay push notifications are not configured"));
    let persisted = Config::load_file_only(&fixture.paths).unwrap();
    assert!(persisted.relay.enabled);
    assert_eq!(persisted.relay.url, url);
    assert_eq!(
        std::fs::read(fixture.paths.relay_secret_file()).unwrap(),
        secret_before
    );
}

#[test]
fn successful_preflight_preserves_config_updates_made_while_health_is_pending() {
    let fixture = Fixture::new();
    let (url, request_received, release_response, health) = delayed_health_fixture();
    let mut command = fixture.command(&["relay", "enable", "--url", &url]);
    let child = command
        .env("FORMLESS_MODEL", "environment-only-model")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    request_received
        .recv_timeout(Duration::from_secs(5))
        .unwrap();

    let mut concurrent = Config::load_file_only(&fixture.paths).unwrap();
    concurrent.provider.model = "updated-during-preflight".into();
    concurrent.save(&fixture.paths).unwrap();
    release_response.send(()).unwrap();
    let output = child.wait_with_output().unwrap();
    health.join().unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let persisted = Config::load_file_only(&fixture.paths).unwrap();
    assert!(persisted.relay.enabled);
    assert_eq!(persisted.relay.url, url);
    assert_eq!(persisted.provider.model, "updated-during-preflight");
}
