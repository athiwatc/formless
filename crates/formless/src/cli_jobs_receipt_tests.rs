use super::job_add_receipt;
use serde_json::json;

#[test]
fn one_shot_job_receipt_includes_resolved_next_run() {
    let receipt = job_add_receipt(&json!({
        "id":"job-42",
        "cron":null,
        "next_run":"2026-12-02T10:30:00+00:00"
    }))
    .unwrap();
    assert_eq!(
        receipt,
        "scheduled job-42 (once)\nNext run: 2026-12-02T10:30:00+00:00"
    );
}

#[test]
fn recurring_job_receipt_shows_the_cron_and_stored_next_run() {
    let receipt = job_add_receipt(
        &json!({"id":"job-42", "cron":"0 9 * * 1-5", "next_run":"2026-12-02T09:00:00+00:00"}),
    )
    .unwrap();
    assert_eq!(
        receipt,
        "scheduled job-42 (0 9 * * 1-5)\nNext run: 2026-12-02T09:00:00+00:00"
    );
}
