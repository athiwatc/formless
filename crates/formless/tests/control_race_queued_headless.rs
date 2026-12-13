//! A queued headless acknowledgement owns no Run and must not attach to an
//! older Run whose events arrived while SendMessage was outstanding.
//! A private fake daemon owns the only socket; no provider or service is used.
#![cfg(unix)]
#[path = "support/unix_fixture_io.rs"]
mod unix_fixture_io;
use formless_core::{Config, Paths, Store};
use formless_protocol::{Event, Request, RequestEnvelope, ServerMessage};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};
use unix_fixture_io::FixtureStream;
#[derive(Clone, Copy, Debug)]
enum StepReply {
    Confirm,
    Reject,
    WrongLimit,
    Incomplete,
    StaleThenDisconnect,
}
struct Fixture {
    exchanges: mpsc::Receiver<Vec<&'static str>>,
    root: tempfile::TempDir,
    paths: Paths,
    session: formless_protocol::SessionInfo,
    stop: Arc<AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
}
impl Fixture {
    fn new() -> Self {
        Self::with_step_reply(StepReply::Confirm)
    }
    fn with_step_reply(reply: StepReply) -> Self {
        let root = tempfile::Builder::new()
            .prefix("fl-qh-")
            .tempdir_in("/tmp")
            .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let paths = Paths::from_dirs(root.path().join("d"), root.path().join("c")).unwrap();
        let mut config = Config::default();
        config.provider.base_url = "http://127.0.0.1:9".into();
        config.provider.model = "unused-private-fixture".into();
        config.naming.enabled = false;
        config.save(&paths).unwrap();
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session(Some("headless acceptance".into()))
            .unwrap();
        let events:Vec<Event> = [
            json!({"type":"run_started","session_id":session.id,"run_id":"older-run-964"}),
            json!({"type":"message_delta","session_id":session.id,"run_id":"older-run-964","delta":"OLDER_ANSWER_MUST_STAY_OUT"}),
            json!({"type":"run_finished","session_id":session.id,"run_id":"older-run-964","status":"completed"}),
        ].into_iter().map(|value|serde_json::from_value(value).unwrap()).collect();
        let socket_path = paths.socket_path();
        assert!(
            socket_path.starts_with(root.path()),
            "fixture socket path escaped its temp directory: {}",
            socket_path.display()
        );
        let listener = UnixListener::bind(socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let exported = session.clone();
        let emitted = events.clone();
        let (completed, exchanges) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let mut peers = Vec::new();
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let stopped = stopped.clone();
                        let session = exported.clone();
                        let events = emitted.clone();
                        let completed = completed.clone();
                        peers.push(std::thread::spawn(move || {
                            let mut trace = Vec::new();
                            serve_peer(stream, stopped, session, events, reply, &mut trace);
                            // Report after EOF, not just after sending the limit reply.
                            if !trace.is_empty() {
                                let _ = completed.send(trace);
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(2))
                    }
                    Err(e) => panic!("private listener: {e}"),
                }
            }
            for peer in peers {
                peer.join().unwrap();
            }
        });
        Self {
            exchanges,
            root,
            paths,
            session,
            stop,
            server: Some(server),
        }
    }
    fn run(
        &self,
        mode: &str,
        quiet: bool,
        file: bool,
        existing_session: bool,
        step_setup: Option<(u32, bool)>,
        attachments: &[&str],
    ) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_formless"));
        command.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .env("FORMLESS_DATA_DIR", &self.paths.data_dir)
            .env("FORMLESS_CONFIG_DIR", &self.paths.config_dir)
            .env("FORMLESS_API_KEY", "private-headless-dummy")
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "error")
            .args(["run", "private headless task", "--output", mode])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if existing_session {
            command.args(["--session", &self.session.id]);
        }
        if let Some((max_steps, pipeline)) = step_setup {
            command.arg("--max-steps").arg(max_steps.to_string());
            if pipeline {
                command.args(["--max-usd", "0"]);
            }
        }
        for name in attachments {
            let path = self.root.path().join(name);
            std::fs::write(&path, b"private fixture").unwrap();
            command.arg("--attach").arg(path);
        }
        if quiet {
            command.arg("--quiet");
        }
        if file {
            command
                .arg("--output-file")
                .arg(self.root.path().join("answer.txt"));
        }
        let mut child = command.spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let out = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let err = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!(
                    "headless output fixture exceeded its deadline; stdout={:?}; stderr={:?}",
                    out.join().unwrap(),
                    err.join().unwrap()
                );
            }
            std::thread::park_timeout(Duration::from_millis(2));
        };
        Output {
            status,
            stdout: out.join().unwrap(),
            stderr: err.join().unwrap(),
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            server.join().unwrap();
        }
    }
}
fn frame(stream: &mut FixtureStream, message: ServerMessage) {
    writeln!(stream, "{}", serde_json::to_string(&message).unwrap()).unwrap();
}
fn serve_peer(
    stream: UnixStream,
    stop: Arc<AtomicBool>,
    session: formless_protocol::SessionInfo,
    events: Vec<Event>,
    reply: StepReply,
    trace: &mut Vec<&'static str>,
) {
    let writer =
        matches!(reply, StepReply::StaleThenDisconnect).then(|| stream.try_clone().unwrap());
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut stream =
        FixtureStream::new(stream, stop.clone(), deadline, Duration::from_millis(50)).unwrap();
    let mut pending = Vec::new();
    let mut chunk = [0u8; 4096];
    while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
        let count = match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(count) => count,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(e) => panic!("private IPC read: {e}"),
        };
        pending.extend_from_slice(&chunk[..count]);
        assert!(pending.len() < 64 * 1024, "bounded fixture NDJSON input");
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let request: RequestEnvelope = serde_json::from_slice(&line).unwrap();
            let send = matches!(request.request, Request::SendMessage { .. });
            let result = match request.request {
                Request::Status | Request::Ping => {
                    json!({"version":env!("CARGO_PKG_VERSION"),"protocol":1,"secure":true,
                           "attachment_limits":formless_core::daemon::attachment_limits()})
                }
                Request::ListSessions => json!([session]),
                Request::CreateSession { .. } => {
                    frame(
                        &mut stream,
                        ServerMessage::err(request.id, "fixture database is locked".into()),
                    );
                    continue;
                }
                Request::Subscribe { .. } => json!({}),
                Request::ListPendingAttachments { session_id } => {
                    assert_eq!(session_id, session.id);
                    json!({"attachments":[]})
                }
                Request::AttachFile {
                    session_id, name, ..
                } => {
                    assert_eq!(session_id, session.id);
                    trace.push("attach");
                    if name == "refused.txt" {
                        // A stale terminal event does not belong to the new task.
                        frame(
                            &mut stream,
                            ServerMessage::Event(events.last().unwrap().clone()),
                        );
                        frame(
                            &mut stream,
                            ServerMessage::err(request.id, "fixture attachment refused".into()),
                        );
                        continue;
                    }
                    json!({"metadata_notice":"photo metadata stripped"})
                }
                Request::SetStepLimit {
                    session_id,
                    max_steps,
                } => {
                    assert_eq!(session_id, session.id);
                    trace.push("limit");
                    let confirmed = json!({
                        "max_steps": max_steps.filter(|n| *n > 0),
                        "active_run": max_steps == Some(0),
                    });
                    match reply {
                        StepReply::Confirm => confirmed,
                        StepReply::Reject => {
                            frame(
                                &mut stream,
                                ServerMessage::err(
                                    request.id,
                                    "fixture rejected --max-steps".into(),
                                ),
                            );
                            continue;
                        }
                        StepReply::WrongLimit => json!({"max_steps":99,"active_run":false}),
                        StepReply::Incomplete => json!({"active_run":false}),
                        StepReply::StaleThenDisconnect => {
                            frame(&mut stream, ServerMessage::ok(request.id - 1, confirmed));
                            // End replies but drain requests to observe any premature launch.
                            writer
                                .as_ref()
                                .unwrap()
                                .shutdown(std::net::Shutdown::Write)
                                .unwrap();
                            continue;
                        }
                    }
                }
                Request::SendMessage { session_id, .. } => {
                    assert_eq!(session_id, session.id);
                    trace.push("send");
                    json!({"queued":true})
                }
                Request::StartPipelineRun {
                    session_id,
                    options,
                    ..
                } => {
                    assert_eq!(session_id, session.id);
                    assert_eq!(options.max_usd, Some(0.0));
                    trace.push("pipeline");
                    json!({"queued":true})
                }
                other => panic!("unexpected private headless request: {other:?}"),
            };
            // Drain premature launches without writing to a disconnected peer.
            if !matches!(reply, StepReply::Confirm)
                && matches!(trace.last().copied(), Some("send" | "pipeline"))
            {
                continue;
            }
            if send {
                for event in &events {
                    frame(&mut stream, ServerMessage::Event(event.clone()));
                }
            }
            frame(
                &mut stream,
                ServerMessage::Response {
                    id: request.id,
                    ok: true,
                    result: Some(result),
                    error: None,
                },
            );
        }
    }
}

#[test]
fn queued_headless_ack_has_no_target_run_or_answer_in_any_output_mode() {
    for mode in ["text", "final", "json", "jsonl-events"] {
        for quiet in [false, true] {
            for file in [false, true] {
                let fixture = Fixture::new();
                let output_path = fixture.root.path().join("answer.txt");
                std::fs::write(&output_path, b"EXISTING_RESULT_FILE_964").unwrap();
                let output = fixture.run(mode, quiet, file, true, None, &[]);
                assert_eq!(
                    output.status.code(),
                    Some(2),
                    "queued SendMessage is not completion: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    String::from_utf8_lossy(&output.stderr)
                        .to_lowercase()
                        .contains("queued"),
                    "queued disposition is material even with --quiet"
                );
                assert_eq!(
                    std::fs::read(&output_path).unwrap(),
                    b"EXISTING_RESULT_FILE_964",
                    "queued Run must not replace existing result file"
                );
                if mode == "json" && !file {
                    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                    assert_eq!(
                        value,
                        json!({
                            "status": "queued", "answer": null, "result": null,
                            "error": null, "session_id": fixture.session.id,
                        })
                    );
                } else {
                    assert!(output.stdout.is_empty(),"queued request cannot stream old events, invent a Run, or produce an answer: {}",String::from_utf8_lossy(&output.stdout));
                }
            }
        }
    }
}

#[test]
fn rejected_session_creation_finishes_the_headless_run() {
    let fixture = Fixture::new();
    let result = fixture.run("text", false, false, false, None, &[]);
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("fixture database is locked"));
    assert!(!fixture.paths.last_run_session_file().exists());
}

#[test]
fn rejected_max_steps_is_reported_before_the_headless_run_continues() {
    for pipeline in [false, true] {
        for reply in [
            StepReply::Reject,
            StepReply::WrongLimit,
            StepReply::Incomplete,
            StepReply::StaleThenDisconnect,
        ] {
            let fixture = Fixture::with_step_reply(reply);
            let path = fixture.root.path().join("answer.txt");
            std::fs::write(&path, b"unchanged").unwrap();
            let limit = if matches!(reply, StepReply::Incomplete) {
                0
            } else {
                1
            };
            let output = fixture.run("text", false, true, true, Some((limit, pipeline)), &[]);
            assert_eq!(output.status.code(), Some(2), "{reply:?}: {output:?}");
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains("--max-steps"), "{reply:?}: {error}");
            if matches!(reply, StepReply::Reject) {
                assert!(error.contains("fixture rejected --max-steps"), "{error}");
            }
            assert!(output.stdout.is_empty());
            assert_eq!(std::fs::read(&path).unwrap(), b"unchanged");
            assert_eq!(
                fixture
                    .exchanges
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap(),
                ["limit"],
                "{reply:?}, pipeline={pipeline}",
            );
        }
    }
}

#[test]
fn attachment_refusal_precedes_step_cap_and_preserves_json_and_files() {
    for pipeline in [false, true] {
        for file in [false, true] {
            let fixture = Fixture::new();
            let path = fixture.root.path().join("answer.txt");
            std::fs::write(&path, b"unchanged").unwrap();
            let output = fixture.run(
                "json",
                true,
                file,
                true,
                Some((1, pipeline)),
                &["accepted.txt", "refused.txt"],
            );
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            let err = String::from_utf8_lossy(&output.stderr);
            assert!(err.contains("fixture attachment refused"), "{err}");
            assert_eq!(err.matches("photo metadata stripped").count(), 1);
            assert_eq!(std::fs::read(&path).unwrap(), b"unchanged");
            if file {
                assert!(output.stdout.is_empty());
            } else {
                assert_eq!(
                    serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                    json!({"session_id":fixture.session.id,"status":"paused","answer":null,
                          "result":null,"error":"fixture attachment refused"}),
                );
            }
            assert_eq!(
                fixture
                    .exchanges
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap(),
                ["attach", "attach"],
            );
        }
    }
}

#[test]
fn confirmed_max_steps_and_explicit_clear_preserve_launch_mode() {
    for (pipeline, launch) in [(false, "send"), (true, "pipeline")] {
        for limit in [1, 0] {
            let fixture = Fixture::new();
            let output = fixture.run("text", false, false, true, Some((limit, pipeline)), &[]);
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("queued"));
            assert_eq!(
                fixture
                    .exchanges
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap(),
                ["limit", launch],
            );
        }
    }
}
