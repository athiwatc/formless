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
    const OMITTED: &str = "[redacted delivery detail]";
    if !detail.contains("://") {
        return detail;
    }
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
    // File labels are free text. The failure marker can be later than
    // the first separator; an audit action already identifies the record.
    let file_failure = receipt
        .strip_prefix("writing ")
        .and_then(|text| text.split_once(" failed: "))
        .is_some_and(|(_, reason)| reason.contains("; "));
    let delivery_record = audit
        || coalesced
        || file_failure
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
            if prefix.contains("://") {
                return OMITTED.into();
            }
            return format!("{prefix}{marker}{host}");
        }
        if !delivery_record || next.is_empty() {
            break;
        }
        receipt = next;
    }
    // Unrecognized legacy delivery text is not a reliable way to
    // distinguish a destination from a repeated diagnostic.
    if delivery_record {
        return OMITTED.into();
    }
    detail
}

/// New writes reject the entire edit on any error. Existing Jobs may
/// predate these rules, so keep each independently validated destination.
#[derive(Default)]
struct DeliveryPlan<'a> {
    notify: bool,
    file: Option<&'a str>,
    webhook: Option<reqwest::Url>,
    errors: Vec<String>,
}

fn delivery_plan(target: &Value) -> DeliveryPlan<'_> {
    let mut plan = DeliveryPlan::default();
    let Some(fields) = target.as_object() else {
        if !target.is_null() {
            plan.errors.push("job delivery must be an object".into());
        }
        return plan;
    };
    if let Some(notify) = fields.get("notify") {
        match notify.as_bool() {
            Some(enabled) => plan.notify = enabled,
            None => plan
                .errors
                .push("job notify target must be a boolean".into()),
        }
    }
    if let Some(file) = fields.get("file") {
        plan.file = file
            .as_str()
            .filter(|path| !path.contains('\0') && Path::new(path).is_absolute());
        if plan.file.is_none() {
            plan.errors
                .push("job file target must be an absolute path".into());
        }
    }
    if let Some(webhook) = fields.get("webhook") {
        match webhook
            .as_str()
            .context("job webhook must be a URL")
            .and_then(webhook_url)
        {
            Ok(url) => plan.webhook = Some(url),
            Err(error) => plan.errors.push(error.to_string()),
        }
    }
    if fields
        .keys()
        .any(|key| !matches!(key.as_str(), "notify" | "file" | "webhook"))
    {
        plan.errors.push("unknown job delivery field".into());
    }
    plan
}

pub(crate) fn validate_delivery(target: &Value) -> Result<()> {
    if let Some(error) = delivery_plan(target).errors.into_iter().next() {
        bail!(error);
    }
    Ok(())
}

// A URL-shaped file label or OS error would make the legacy receipt reader
// hide every destination's status. Format the receipt, not the destination.
fn file_receipt(path: &str, result: Result<()>) -> String {
    let ambiguous = path.contains("://");
    let label = if ambiguous { "[file]" } else { path };
    match result {
        Ok(()) => format!("appended to {label}"),
        Err(error) => {
            let cause = error.to_string();
            let reason = if ambiguous || cause.contains("://") {
                "details omitted"
            } else {
                &cause
            };
            format!("writing {label} failed: {reason}")
        }
    }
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
    let plan = delivery_plan(target);
    let mut out: Vec<_> = plan
        .errors
        .into_iter()
        .map(|error| format!("invalid job delivery: {error}"))
        .collect();
    if plan.notify {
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
    if let Some(path) = plan.file {
        let entry = format!(
            "\n## {} — {} ({status})\n\n{}\n",
            Local::now().format("%Y-%m-%d %H:%M"),
            job.prompt,
            answer.trim()
        );
        let destination = path.to_owned();
        let result = blocking(move || append(&destination, &entry)).await;
        out.push(file_receipt(path, result));
    }
    if let Some(url) = plan.webhook {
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
    fn legacy_outputs_are_planned_independently_but_new_settings_stay_atomic() {
        let file = std::env::temp_dir().join("scheduled-report.md");
        let mixed = json!({"notify": true, "file": file, "webhook": "http://reports.example.invalid/daily"});
        let plan = delivery_plan(&mixed);
        assert!(plan.notify);
        assert_eq!(plan.file, file.to_str());
        assert!(plan.webhook.is_none());
        assert_eq!(plan.errors, ["job webhook requires HTTPS"]);

        let store = Store::open_in_memory().unwrap();
        let job = store
            .create_job("fixture", None, None, "", true, "user")
            .unwrap();
        let prior = json!({"notify": true});
        store.set_job_options(&job.id, None, Some(&prior)).unwrap();
        assert!(store
            .set_job_options(&job.id, Some("queue"), Some(&mixed))
            .is_err());
        let saved = store.get_job(&job.id).unwrap().unwrap();
        assert_eq!(saved.overlap, job.overlap);
        assert_eq!(saved.deliver, Some(prior));
    }

    #[test]
    fn invalid_siblings_do_not_replace_or_enable_a_destination() {
        let mixed = json!({"notify": "yes", "file": "relative.md", "other": true, "webhook": "https://reports.example.invalid/daily"});
        let plan = delivery_plan(&mixed);
        assert!(!plan.notify);
        assert!(plan.file.is_none());
        assert_eq!(
            plan.webhook.unwrap().host_str(),
            Some("reports.example.invalid")
        );
        assert_eq!(plan.errors.len(), 3);
        assert!(validate_delivery(&mixed).is_err());
        for disabled in [Value::Null, json!({}), json!({"notify":false})] {
            let plan = delivery_plan(&disabled);
            assert!(!plan.notify && plan.file.is_none() && plan.webhook.is_none());
            assert!(plan.errors.is_empty());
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
    fn new_file_receipts_preserve_each_outcome_without_repeating_url_like_labels() {
        let path = "/reports/phase://weekly.md";
        let saved = file_receipt(path, Ok(()));
        let failed = file_receipt(path, Err(anyhow!("cannot write {path}")));
        assert_eq!(saved, "appended to [file]");
        assert_eq!(failed, "writing [file] failed: details omitted");
        for file in [saved, failed] {
            assert_eq!(receipt_detail(file.clone(), false), file);
            let row = format!("notified; {file}; posted to reports.example.invalid");
            assert_eq!(receipt_detail(row.clone(), false), row);
            let audit = format!("job1: {row}");
            assert_eq!(receipt_detail(audit.clone(), true), audit);
        }

        let plain = "/reports/weekly.md";
        assert_eq!(
            file_receipt(plain, Ok(())),
            "appended to /reports/weekly.md"
        );
        assert_eq!(
            file_receipt(plain, Err(anyhow!("offline"))),
            "writing /reports/weekly.md failed: offline"
        );
        assert_eq!(
            file_receipt(plain, Err(anyhow!("cannot write {path}"))),
            "writing /reports/weekly.md failed: details omitted"
        );
        assert_eq!(
            receipt_detail(
                format!("appended to {path}; posted to reports.example.invalid"),
                false
            ),
            "[redacted delivery detail]"
        );
    }

    #[test]
    fn ordinary_file_receipts_keep_their_label_and_ambiguous_audits_use_a_placeholder() {
        let record = "writing /reports/week; summary.md failed: offline; posted to https://reports.example.invalid/daily";
        let expected =
            "writing /reports/week; summary.md failed: offline; posted to reports.example.invalid";
        assert_eq!(receipt_detail(record.into(), false), expected);
        assert_eq!(
            receipt_detail(format!("job1: {record}"), true),
            format!("job1: {expected}")
        );

        let note = "see team notes at https://docs.example.invalid/guide";
        assert_eq!(receipt_detail(note.into(), false), note);
        assert_eq!(
            receipt_detail(format!("job1: {note}"), true),
            "[redacted delivery detail]"
        );
        assert_eq!(
            receipt_detail("job1: notified".into(), true),
            "job1: notified"
        );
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
