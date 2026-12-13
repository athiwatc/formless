use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use formless_runtime::{execute, set_io_limits, Capabilities, ExecRequest, HostMode, NoHostOps};
use serde_json::{json, Value};
use std::fmt::Write as FmtWrite;
use std::io::Write as IoWrite;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const HELPER_ARGS: &[&str] = &[
    "--exact",
    "process_output_fixture_helper",
    "--ignored",
    "--nocapture",
];
const STDOUT_MARKER: &str = "__FORMLESS_PROCESS_OUTPUT_STDOUT__";
const STDERR_MARKER: &str = "__FORMLESS_PROCESS_OUTPUT_STDERR__";
const STDOUT_HEX_ENV: &str = "FL_PROCESS_OUTPUT_STDOUT_HEX";
const STDERR_HEX_ENV: &str = "FL_PROCESS_OUTPUT_STDERR_HEX";
const STDOUT_MARKER_ENV: &str = "FL_PROCESS_OUTPUT_STDOUT_MARKER";
const STDERR_MARKER_ENV: &str = "FL_PROCESS_OUTPUT_STDERR_MARKER";
const CHILD_MODE_ENV: &str = "FL_PROCESS_OUTPUT_CHILD_MODE";
const CHILD_MODE_TOKEN: &str = "formless-process-output-child-v1";

fn hex(bytes: &[u8]) -> String {
    let mut value = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut value, "{byte:02x}").unwrap();
    }
    value
}

fn decode_hex(value: &str) -> Vec<u8> {
    assert_eq!(value.len() % 2, 0);
    let (pairs, remainder) = value.as_bytes().as_chunks::<2>();
    assert!(remainder.is_empty());
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn run_process(
    cap: usize,
    stdout: &[u8],
    stderr: &[u8],
    encoding: Option<&str>,
    mode: HostMode,
    stdout_marker: bool,
    stderr_marker: bool,
) -> Value {
    set_io_limits(1 << 20, cap as u64, 1 << 20);
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let args = HELPER_ARGS
        .iter()
        .map(|arg| (*arg).to_string())
        .collect::<Vec<_>>();
    let req = ExecRequest {
        code: "function run(i) { const options = {env: i.env}; if (i.encoding) options.encoding = i.encoding; return process.run(i.cmd, i.args, options); }".into(),
        input: json!({
            "cmd": executable,
            "args": args,
            "encoding": encoding,
            "env": {
                "FL_PROCESS_OUTPUT_STDOUT_HEX": hex(stdout),
                "FL_PROCESS_OUTPUT_STDERR_HEX": hex(stderr),
                "FL_PROCESS_OUTPUT_STDOUT_MARKER": if stdout_marker { "1" } else { "0" },
                "FL_PROCESS_OUTPUT_STDERR_MARKER": if stderr_marker { "1" } else { "0" },
                "FL_PROCESS_OUTPUT_CHILD_MODE": CHILD_MODE_TOKEN,
            }
        }),
        output_schema: None,
        caps: Capabilities::parse(&[
            format!("process:{executable}"),
            format!("env:{STDOUT_HEX_ENV}"),
            format!("env:{STDERR_HEX_ENV}"),
            format!("env:{STDOUT_MARKER_ENV}"),
            format!("env:{STDERR_MARKER_ENV}"),
            format!("env:{CHILD_MODE_ENV}"),
        ])
        .unwrap(),
        memory_mb: 64,
        mode,
        cancel: Arc::new(AtomicBool::new(false)),
        overlay: None,
        activity: None,
        modules: Default::default(),
    };
    execute(&req, Arc::new(NoHostOps)).unwrap().output
}

fn prefix_before_marker(output: &Value, marker: &str) -> String {
    let text = output.as_str().unwrap();
    text[..text.find(marker).unwrap()].to_string()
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
#[ignore = "private child used by process output cap tests"]
fn process_output_fixture_helper() {
    if !is_private_child() {
        return;
    }
    let stdout = decode_hex(&std::env::var(STDOUT_HEX_ENV).unwrap());
    let stderr = decode_hex(&std::env::var(STDERR_HEX_ENV).unwrap());
    if std::env::var(STDOUT_MARKER_ENV).unwrap() == "1" {
        let mut combined = STDOUT_MARKER.as_bytes().to_vec();
        combined.extend_from_slice(&stdout);
        if combined.len() >= 65_536 || stderr.len() >= 65_536 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let mut out = std::io::stdout().lock();
        out.write_all(&combined).unwrap();
        out.flush().unwrap();
    } else {
        let mut out = std::io::stdout().lock();
        out.write_all(&stdout).unwrap();
        out.flush().unwrap();
    }
    if std::env::var(STDERR_MARKER_ENV).unwrap() == "1" {
        let mut combined = STDERR_MARKER.as_bytes().to_vec();
        combined.extend_from_slice(&stderr);
        if combined.len() >= 65_536 || stdout.len() >= 65_536 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let mut err = std::io::stderr().lock();
        err.write_all(&combined).unwrap();
        err.flush().unwrap();
    } else {
        let mut err = std::io::stderr().lock();
        err.write_all(&stderr).unwrap();
        err.flush().unwrap();
    }
    std::process::exit(0);
}

#[test]
fn live_process_run_caps_unicode_and_exact_bytes_independently() {
    let calibration = run_process(1 << 20, &[], &[], None, HostMode::Live, true, true);
    let stdout_prefix = prefix_before_marker(&calibration["stdout"], STDOUT_MARKER);
    let stderr_prefix = prefix_before_marker(&calibration["stderr"], STDERR_MARKER);

    for (character, bytes_kept) in [("¢", 1), ("€", 2), ("🧭", 3)] {
        let mut bytes = b"a".to_vec();
        bytes.extend_from_slice(character.as_bytes());
        bytes.push(b'Z');
        let cap =
            (stdout_prefix.len() + STDOUT_MARKER.len() + 1 + bytes_kept).max(stderr_prefix.len());
        let output = run_process(cap, &bytes, &[], None, HostMode::Live, true, false);
        assert_eq!(
            output["stdout"],
            format!("{stdout_prefix}{STDOUT_MARKER}a"),
            "{character} boundary"
        );
        assert_eq!(output["stdout_cap_truncated"], true);
        assert_eq!(output["stderr_cap_truncated"], false);
        assert_eq!(output["truncated"], true);
    }

    let stream_boundary = 65_535;
    let stdout_padding = stream_boundary - STDOUT_MARKER.len();
    let mut stdout_bytes = vec![b'A'; stdout_padding];
    stdout_bytes.extend_from_slice("🧭".as_bytes());
    stdout_bytes.push(b'Z');
    let output = run_process(
        stdout_prefix.len() + stream_boundary + 3,
        &stdout_bytes,
        b"short stderr",
        None,
        HostMode::Live,
        true,
        false,
    );
    assert_eq!(
        output["stdout"],
        format!(
            "{stdout_prefix}{STDOUT_MARKER}{}",
            "A".repeat(stdout_padding)
        )
    );
    assert_eq!(output["stderr"], format!("{stderr_prefix}short stderr"));
    assert_eq!(output["stdout_cap_truncated"], true);
    assert_eq!(output["stderr_cap_truncated"], false);
    assert_eq!(output["truncated"], true);

    let stderr_padding = stream_boundary - STDERR_MARKER.len();
    let mut stderr_bytes = vec![b'B'; stderr_padding];
    stderr_bytes.extend_from_slice("🧭".as_bytes());
    stderr_bytes.push(b'Z');
    let output = run_process(
        stderr_prefix.len() + stream_boundary + 3,
        b"short stdout",
        &stderr_bytes,
        None,
        HostMode::Live,
        false,
        true,
    );
    assert_eq!(output["stdout"], format!("{stdout_prefix}short stdout"));
    assert_eq!(
        output["stderr"],
        format!(
            "{stderr_prefix}{STDERR_MARKER}{}",
            "B".repeat(stderr_padding)
        )
    );
    assert_eq!(output["stdout_cap_truncated"], false);
    assert_eq!(output["stderr_cap_truncated"], true);
    assert_eq!(output["truncated"], true);

    let base64_bytes = b"ASCII:\xf0\x9f\xa7\xadZ";
    let base64_cap = stdout_prefix.len() + STDOUT_MARKER.len() + 8;
    let output = run_process(
        base64_cap,
        base64_bytes,
        &[],
        Some("base64"),
        HostMode::Live,
        true,
        false,
    );
    let mut exact_prefix = stdout_prefix.as_bytes().to_vec();
    exact_prefix.extend_from_slice(STDOUT_MARKER.as_bytes());
    exact_prefix.extend_from_slice(b"ASCII:\xf0\x9f");
    assert_eq!(
        STANDARD.decode(output["stdout"].as_str().unwrap()).unwrap(),
        exact_prefix
    );
    assert_eq!(output["stdout_cap_truncated"], true);
    assert_eq!(output["stderr_cap_truncated"], false);

    let malformed = run_process(
        stdout_prefix.len() + STDOUT_MARKER.len() + 2,
        b"a\xffb",
        &[],
        None,
        HostMode::Live,
        true,
        false,
    );
    assert_eq!(
        malformed["stdout"],
        format!("{stdout_prefix}{STDOUT_MARKER}a�")
    );
    assert_eq!(malformed["stdout_cap_truncated"], true);

    let incomplete = run_process(
        stdout_prefix.len() + STDOUT_MARKER.len() + 3,
        b"a\xe2\x82b",
        &[],
        None,
        HostMode::Live,
        true,
        false,
    );
    assert_eq!(
        incomplete["stdout"],
        format!("{stdout_prefix}{STDOUT_MARKER}a�")
    );
    assert_eq!(incomplete["stdout_cap_truncated"], true);

    let exact_cap = (stdout_prefix.len() + STDOUT_MARKER.len() + 5).max(stderr_prefix.len());
    let exact_bytes = vec![b'x'; exact_cap - stdout_prefix.len() - STDOUT_MARKER.len()];
    let exact_text = String::from_utf8(exact_bytes.clone()).unwrap();
    let exact = run_process(
        exact_cap,
        &exact_bytes,
        &[],
        None,
        HostMode::Live,
        true,
        false,
    );
    assert_eq!(
        exact["stdout"],
        format!("{stdout_prefix}{STDOUT_MARKER}{exact_text}")
    );
    assert_eq!(exact["stdout_cap_truncated"], false);
    assert_eq!(exact["truncated"], false);

    let empty_payload_cap = stdout_prefix.len().max(stderr_prefix.len()).max(1);
    let empty_payload = run_process(
        empty_payload_cap,
        &[],
        &[],
        None,
        HostMode::Live,
        false,
        false,
    );
    assert_eq!(empty_payload["stdout"], stdout_prefix);
    assert_eq!(empty_payload["stderr"], stderr_prefix);
    assert_eq!(empty_payload["stdout_cap_truncated"], false);
    assert_eq!(empty_payload["stderr_cap_truncated"], false);
    assert_eq!(empty_payload["truncated"], false);

    let real = run_process(1 << 20, b"live", &[], None, HostMode::Live, true, false);
    let stub = run_process(1 << 20, b"live", &[], None, HostMode::DryRun, true, false);
    for field in [
        "code",
        "signal",
        "stdout",
        "stderr",
        "timed_out",
        "killed",
        "truncated",
        "stdout_cap_truncated",
        "stderr_cap_truncated",
    ] {
        assert!(real.get(field).is_some(), "live result lacks {field}");
        assert!(stub.get(field).is_some(), "stub result lacks {field}");
    }
    assert_eq!(stub["dry_run"], true);
    assert!(real.get("dry_run").is_none());
    assert_eq!(stub["stdout_cap_truncated"], false);
    assert_eq!(stub["stderr_cap_truncated"], false);

    set_io_limits(1 << 20, 16 << 20, 1 << 20);
}
