//! User-configured destinations for completed job firings.
use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::Local;
use formless_protocol::JobInfo;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(15);
const MAX_WEBHOOK_BYTES: usize = 64 * 1024;

fn webhook_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw).context("invalid job webhook URL")?;
    ensure!(url.scheme() == "https", "job webhook requires HTTPS");
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "job webhook credentials in the authority are unsupported"
    );
    let host = url
        .host_str()
        .context("job webhook requires a host")?
        .trim_matches(['[', ']']);
    ensure!(
        !host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
            && !host
                .to_ascii_lowercase()
                .trim_end_matches('.')
                .ends_with(".localhost"),
        "job webhook requires a public host"
    );
    if let Ok(ip) = host.parse() {
        ensure!(
            !formless_runtime::non_public(ip),
            "job webhook requires a public address"
        );
    }
    Ok(url)
}

/// Older receipts embedded the full URL and repeated it in HTTP errors. Preserve
/// earlier target results, and rebuild the webhook suffix from its host only.
pub(crate) fn receipt_detail(detail: String, audit: bool) -> String {
    // Only job.deliver audit records prepend "<job id>: ". Earlier outcomes
    // contain free text (including filenames), not fixed-length fields.
    let mut receipt = detail
        .split_once(": ")
        .filter(|(id, _)| audit && !id.contains(char::is_whitespace))
        .map_or(detail.as_str(), |(_, rest)| rest);
    let first = receipt.split("; ").next().unwrap_or_default();
    let coalesced = first
        .strip_prefix("ran late, ")
        .and_then(|s| s.strip_suffix(" firing(s) coalesced"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let has_earlier_outcome = coalesced
        || (first.starts_with("writing ") && first.contains(" failed: "))
        || [
            "notified; ",
            "notify failed: ",
            "appended to ",
            "ran late; ",
        ]
        .iter()
        .any(|prefix| receipt.starts_with(prefix));
    // The webhook is always last. Stop at its first matching boundary;
    // never copy any of the diagnostic that follows it.
    loop {
        let (segment, next) = receipt.split_once("; ").unwrap_or((receipt, ""));
        for marker in ["posted to ", "webhook "] {
            let Some(rest) = segment.strip_prefix(marker) else {
                continue;
            };
            let Some(target) = rest.split_whitespace().next() else {
                continue;
            };
            if !target.contains("://") {
                continue;
            }
            if marker == "webhook " && !rest.contains(" answered ") && !rest.contains(" failed:") {
                continue;
            }
            let host = reqwest::Url::parse(target)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_else(|| "[redacted]".into());
            let prefix = &detail[..detail.len() - receipt.len()];
            return format!("{prefix}{marker}{host}");
        }
        if !has_earlier_outcome || next.is_empty() {
            break;
        }
        receipt = next;
    }
    detail
}

pub(crate) fn validate_delivery(target: &Value) -> Result<()> {
    if target.is_null() {
        return Ok(());
    }
    for (key, value) in target
        .as_object()
        .context("job delivery must be an object")?
    {
        match key.as_str() {
            "notify" => ensure!(value.is_boolean(), "job notify target must be a boolean"),
            "file" => ensure!(
                value
                    .as_str()
                    .is_some_and(|s| !s.contains('\0') && Path::new(s).is_absolute()),
                "job file target must be an absolute path"
            ),
            "webhook" => {
                webhook_url(value.as_str().context("job webhook must be a URL")?)?;
            }
            _ => bail!("unknown job delivery field"),
        }
    }
    Ok(())
}

fn append(path: &str, entry: &str) -> Result<()> {
    let path = Path::new(path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "job file target must be a regular file"
    );
    file.write_all(entry.as_bytes())?;
    Ok(())
}

async fn blocking<F>(operation: F) -> Result<()>
where
    F: FnOnce() -> Result<()> + Send + 'static,
{
    // A late blocking worker keeps its permit until its OS call returns.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    tokio::time::timeout(DEADLINE, async {
        let permit = SLOTS.acquire().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            operation()
        })
        .await?
    })
    .await
    .context("job delivery timed out")?
}

fn webhook_body(job: &JobInfo, sid: Option<&str>, status: &str, answer: &str) -> Result<Vec<u8>> {
    ensure!(
        job.prompt.len().saturating_add(answer.len()) <= MAX_WEBHOOK_BYTES,
        "job webhook payload exceeds 64 KiB"
    );
    let body = serde_json::to_vec(
        &json!({"job_id": job.id, "prompt":job.prompt, "status":status,"answer":answer,"session_id":sid}),
    )?;
    ensure!(
        body.len() <= MAX_WEBHOOK_BYTES,
        "job webhook payload exceeds 64 KiB"
    );
    Ok(body)
}

async fn post(url: &reqwest::Url, body: Vec<u8>) -> Result<()> {
    let deadline = Instant::now() + DEADLINE;
    let client = crate::import_url::public_https_client(url, deadline).await?;
    let response = client
        .post(url.clone())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .timeout(deadline.saturating_duration_since(Instant::now()))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(response.status().is_success(), "HTTP {}", response.status());
    Ok(())
}

/// Deliver configured outputs for callers that have a Job with a known target Session.
pub async fn deliver(
    target: &Value,
    _http: &reqwest::Client,
    job: &JobInfo,
    status: &str,
    answer: &str,
) -> Vec<String> {
    deliver_for_session(target, job, job.session_id.as_deref(), status, answer).await
}

pub(crate) async fn deliver_for_session(
    target: &Value,
    job: &JobInfo,
    sid: Option<&str>,
    status: &str,
    answer: &str,
) -> Vec<String> {
    if let Err(error) = validate_delivery(target) {
        return vec![format!("invalid job delivery: {error}")];
    }
    let mut out = Vec::new();
    if target["notify"] == true {
        let title = format!("Job {}: {status}", job.id);
        let body: String = answer.chars().take(200).collect();
        let result = blocking(move || {
            formless_runtime::desktop_notify(&title, &body).map_err(|e| anyhow!("{e}"))
        })
        .await;
        out.push(match result {
            Ok(()) => "notified".into(),
            Err(e) => format!("notify failed: {e}"),
        });
    }
    if let Some(path) = target["file"].as_str() {
        let entry = format!(
            "\n## {} — {} ({status})\n\n{}\n",
            Local::now().format("%Y-%m-%d %H:%M"),
            job.prompt,
            answer.trim()
        );
        let destination = path.to_owned();
        let result = blocking(move || append(&destination, &entry)).await;
        out.push(match result {
            Ok(()) => format!("appended to {path}"),
            Err(e) => format!("writing {path} failed: {e}"),
        });
    }
    if let Some(raw) = target["webhook"].as_str() {
        match webhook_url(raw) {
            Ok(url) => {
                let host = url.host_str().unwrap_or_default();
                let result = match webhook_body(job, sid, status, answer) {
                    Ok(body) => post(&url, body).await,
                    Err(error) => Err(error),
                };
                out.push(match result {
                    Ok(()) => format!("posted to {host}"),
                    Err(error) => format!("webhook {host} failed: {error}"),
                });
            }
            Err(error) => out.push(format!("invalid job webhook: {error}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    #[test]
    fn validates_targets_before_persisting_any_option() {
        let store = Store::open_in_memory().unwrap();
        let job = store
            .create_job("fixture", None, None, "", true, "user")
            .unwrap();
        for target in [
            json!({"file":"relative.txt"}),
            json!({"notify":"yes"}),
            json!({"extra":true}),
            json!({"webhook":"http://example.org"}),
            json!({"webhook":"https://localhost/hook"}),
        ] {
            assert!(store
                .set_job_options(&job.id, Some("queue"), Some(&target))
                .is_err());
            assert_eq!(
                store.get_job(&job.id).unwrap().unwrap().overlap,
                job.overlap
            );
        }
        for target in [
            Value::Null,
            json!({}),
            json!({"notify":false}),
            json!({"webhook":"https://hooks.example.org/secret", "file":std::env::temp_dir().join("job.md")}),
        ] {
            validate_delivery(&target).unwrap();
        }
    }

    #[test]
    fn historic_receipts_discard_url_secrets_and_repeated_error_details() {
        let src = "job1: notified; webhook https://example.org/private?key=secret failed: request to https://example.org/private?key=secret";
        assert_eq!(
            receipt_detail(src.into(), true),
            "job1: notified; webhook example.org"
        );
        assert_eq!(
            receipt_detail("posted to hooks.example.org".into(), false),
            "posted to hooks.example.org"
        );
    }

    #[test]
    fn historical_webhook_is_a_delivery_segment_not_an_incidental_word() {
        for (original, expected) in [
            ("ran late, 3 firing(s) coalesced; notified; posted to https://hooks.example.invalid/report", "ran late, 3 firing(s) coalesced; notified; posted to hooks.example.invalid"),
            ("notified; appended to /reports/posted to team.md; posted to https://hooks.example.invalid/report", "notified; appended to /reports/posted to team.md; posted to hooks.example.invalid"),
            ("notify failed: webhook notification unavailable; webhook https://hooks.example.invalid/review answered 404 Not Found", "notify failed: webhook notification unavailable; webhook hooks.example.invalid"),
            ("writing /reports/webhook report.md failed: offline; webhook https://hooks.example.invalid/review failed: request to https://hooks.example.invalid/review", "writing /reports/webhook report.md failed: offline; webhook hooks.example.invalid"),
        ] {
            assert_eq!(receipt_detail(original.into(), false), expected);
        }
        for note in [
            "notified; posted to hooks.example.invalid",
            "webhook hooks.example.invalid failed: HTTP 404",
            "paused: webhook https://docs.example.invalid/help",
            "webhook https://docs.example.invalid/help is documented here",
            "writing notes; posted to https://docs.example.invalid/help",
            "ran late, missed the meeting; posted to https://docs.example.invalid/help",
            "see notes; posted to https://docs.example.invalid/help",
        ] {
            assert_eq!(receipt_detail(note.into(), false), note);
        }
    }

    #[test]
    fn legacy_delivery_views_redact_before_filtering_and_leave_other_actions_alone() {
        let store = Store::open_in_memory().unwrap();
        let job = store
            .create_job("fixture", None, None, "", true, "user")
            .unwrap();
        let record = "appended to /reports/webhook note.md; webhook https://hooks.example.invalid/monthly-report failed: request to https://hooks.example.invalid/monthly-report";
        let expected = "appended to /reports/webhook note.md; webhook hooks.example.invalid";
        store
            .job_run_start(&job.id, None, "scheduled", "completed", record)
            .unwrap();
        assert_eq!(store.job_runs(&job.id, 1).unwrap()[0].detail, expected);
        let audit = format!("{}: {record}", job.id);
        store.audit("daemon", "job.deliver", &audit).unwrap();
        let shown = format!("{}: {expected}", job.id);
        assert_eq!(
            store.recent_audit(Some("job.deliver"), 1).unwrap()[0].2,
            shown
        );
        assert_eq!(
            store
                .list_audit(Some("hooks.example.invalid"), None, 1)
                .unwrap()[0]
                .detail,
            shown
        );
        assert!(store
            .list_audit(Some("monthly-report"), None, 1)
            .unwrap()
            .is_empty());
        store.audit("user", "unrelated", &audit).unwrap();
        assert_eq!(
            store.list_audit(Some("monthly-report"), None, 1).unwrap()[0].detail,
            audit
        );
    }

    #[test]
    fn webhook_body_uses_the_actual_session_and_bounds_serialized_bytes() {
        let store = Store::open_in_memory().unwrap();
        let job = store
            .create_job("fixture", None, None, "", true, "user")
            .unwrap();
        let bytes = webhook_body(&job, Some("actual"), "completed", "ok").unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["session_id"],
            "actual"
        );
        assert!(
            webhook_body(&job, None, "completed", &"\n".repeat(MAX_WEBHOOK_BYTES / 2)).is_err()
        );
    }

    #[test]
    fn late_delivery_keeps_original_history_and_completion_time() {
        let store = Store::open_in_memory().unwrap();
        let job = store
            .create_job("fixture", None, None, "", true, "user")
            .unwrap();
        let id = store
            .job_run_start(&job.id, None, "scheduled", "running", "ran late")
            .unwrap();
        store
            .job_run_finish(&id, "completed", "", Some(1.0))
            .unwrap();
        let before = store.job_runs(&job.id, 1).unwrap().remove(0);
        store.append_job_delivery_detail(&id, "notified").unwrap();
        let after = store.job_runs(&job.id, 1).unwrap().remove(0);
        assert_eq!(after.detail, "ran late; notified");
        assert_eq!(after.finished_at, before.finished_at);
        assert_eq!(after.cost, before.cost);
    }
}
