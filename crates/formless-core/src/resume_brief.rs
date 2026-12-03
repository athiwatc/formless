use super::*;
use chrono::{DateTime, Utc};
use formless_protocol::{
    Event, MessageInfo, PendingSteps, PlanItem, ResumeBriefSections, RunFileInfo,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const EMPTY: &str = "None recorded.";
const MAX_SECTION_BYTES: usize = 8192;
const MAX_BRIEF_BYTES: usize = 32768;

fn explicit(value: String) -> String {
    if value.trim().is_empty() {
        EMPTY.to_string()
    } else {
        value
    }
}

fn normalize(mut sections: ResumeBriefSections) -> ResumeBriefSections {
    sections.goal = explicit(sections.goal);
    sections.done = explicit(sections.done);
    sections.in_progress = explicit(sections.in_progress);
    sections.blocked_on = explicit(sections.blocked_on);
    sections.next_step = explicit(sections.next_step);
    sections.open_questions = explicit(sections.open_questions);
    sections.key_decisions = explicit(sections.key_decisions);
    sections.pending_handles = explicit(sections.pending_handles);
    sections.artifacts = explicit(sections.artifacts);
    sections.last_verified_state = explicit(sections.last_verified_state);
    sections
}

fn excerpt(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let text: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{text}…")
    } else {
        text
    }
}

fn timestamp(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn age_seconds(value: Option<&str>, now: DateTime<Utc>) -> Option<i64> {
    timestamp(value?).map(|time| now.signed_duration_since(time).num_seconds().max(0))
}

fn idle_age_seconds(
    run_ended_at: Option<&str>,
    last_viewed_at: Option<&str>,
    now: DateTime<Utc>,
) -> Option<i64> {
    let run_ended_at = run_ended_at.and_then(timestamp);
    let last_viewed_at = last_viewed_at.and_then(timestamp);
    let reference = match (run_ended_at, last_viewed_at) {
        (Some(run_ended), Some(viewed)) => run_ended.max(viewed),
        (Some(run_ended), None) => run_ended,
        (None, Some(viewed)) => viewed,
        (None, None) => return None,
    };
    Some(now.signed_duration_since(reference).num_seconds().max(0))
}

fn age_label(seconds: Option<i64>) -> String {
    let Some(seconds) = seconds else {
        return "age unavailable".into();
    };
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86399 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

fn brief_eligibility(
    status: &str,
    idle_seconds: Option<i64>,
    idle_hours: u64,
    checkpoint_at: Option<&str>,
    last_viewed_at: Option<&str>,
) -> (bool, bool) {
    let idle_threshold = idle_hours.saturating_mul(3600);
    let idle = status != "running" && idle_seconds.is_some_and(|age| age as u64 > idle_threshold);
    let compacted = checkpoint_at.and_then(timestamp).is_some_and(|checkpoint| {
        last_viewed_at
            .and_then(timestamp)
            .is_none_or(|viewed| checkpoint > viewed)
    });
    (idle, compacted)
}

fn reason(status: &str, error: Option<&str>) -> String {
    if let Some(error) = error.filter(|error| !error.trim().is_empty()) {
        return excerpt(error, 1000);
    }
    match status {
        "completed" => "completed normally".into(),
        "paused" => "paused while awaiting input".into(),
        "interrupted" => "interrupted".into(),
        "failed" => "failed; no error detail was recorded".into(),
        "running" => "still running".into(),
        "" => EMPTY.into(),
        other => format!("ended with status {other}"),
    }
}

fn handle_value(
    kind: &str,
    id: &str,
    label: &str,
    run_started_at: Option<&str>,
    now: DateTime<Utc>,
) -> Value {
    let age = age_seconds(run_started_at, now);
    json!({
        "id": id,
        "kind": kind,
        "label": excerpt(label, 1000),
        "age_seconds": age,
        "age": age_label(age),
        "age_basis": if run_started_at.is_some() { "Run start" } else { "unknown" },
    })
}

fn pending_handles(
    session_id: &str,
    events: &[Event],
    steps: &PendingSteps,
    run_started_at: Option<&str>,
    now: DateTime<Utc>,
) -> Vec<Value> {
    let mut handles = BTreeMap::<String, Value>::new();
    for event in events
        .iter()
        .filter(|event| event.session_id() == Some(session_id))
    {
        let (kind, id, label) = match event {
            Event::ApprovalRequested {
                approval_id,
                tool_name,
                ..
            } => ("Approval", approval_id.as_str(), tool_name.as_str()),
            Event::UserQuestion {
                question_id,
                question,
                ..
            } => ("Question", question_id.as_str(), question.as_str()),
            Event::HarnessPermissionRequested {
                permission_id,
                title,
                ..
            } => ("Permission", permission_id.as_str(), title.as_str()),
            Event::InvocationPending {
                invocation_id,
                handle,
                tool_name,
                ..
            } => (
                "Invocation",
                invocation_id.as_deref().unwrap_or(handle),
                tool_name.as_str(),
            ),
            Event::InvocationStalled {
                invocation_id,
                handle,
                tool_name,
                ..
            } => (
                "Invocation",
                invocation_id.as_deref().unwrap_or(handle),
                tool_name.as_str(),
            ),
            _ => continue,
        };
        handles
            .entry(format!("{kind}:{id}"))
            .or_insert_with(|| handle_value(kind, id, label, run_started_at, now));
    }
    for step in &steps.prompts {
        handles
            .entry(format!("Step:{}", step.step_id))
            .or_insert_with(|| {
                handle_value("Step", &step.step_id, &step.tool_name, run_started_at, now)
            });
    }
    handles.into_values().collect()
}

fn handle_lines(handles: &[Value]) -> String {
    if handles.is_empty() {
        return EMPTY.into();
    }
    handles
        .iter()
        .map(|handle| {
            format!(
                "{} {}: {} ({}; age based on {})",
                handle["kind"].as_str().unwrap_or("Pending"),
                handle["id"].as_str().unwrap_or("unknown"),
                handle["label"].as_str().unwrap_or(""),
                handle["age"].as_str().unwrap_or("age unavailable"),
                handle["age_basis"].as_str().unwrap_or("unknown"),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn question_lines(session_id: &str, events: &[Event]) -> String {
    let questions: BTreeSet<String> = events
        .iter()
        .filter_map(|event| match event {
            Event::UserQuestion {
                session_id: owner,
                question,
                ..
            } if owner == session_id => Some(excerpt(question, 1000)),
            _ => None,
        })
        .collect();
    if questions.is_empty() {
        EMPTY.into()
    } else {
        questions.into_iter().collect::<Vec<_>>().join("\n")
    }
}

fn build_sections(
    messages: &[MessageInfo],
    plan: &[PlanItem],
    status: &str,
    error: Option<&str>,
    files: &[RunFileInfo],
    recap: &Value,
    pending: &[Value],
    events: &[Event],
    session_id: &str,
) -> ResumeBriefSections {
    let latest_user = messages
        .iter()
        .rposition(|message| message.role == "user" && message.generated_by.is_none());
    let goal = latest_user
        .and_then(|index| messages.get(index))
        .map(|message| excerpt(&message.content, 2000))
        .unwrap_or_default();
    let done = latest_user
        .map(|index| &messages[index + 1..])
        .unwrap_or(messages)
        .iter()
        .rev()
        .find(|message| message.role == "assistant" && !message.content.trim().is_empty())
        .map(|message| excerpt(&message.content, 2000))
        .unwrap_or_default();
    let in_progress = plan
        .iter()
        .filter(|item| item.status == "in_progress")
        .map(|item| item.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let next_step = plan
        .iter()
        .find(|item| item.status == "pending")
        .map(|item| item.content.clone())
        .unwrap_or_default();
    let stop_reason = reason(status, error);
    let blocked_on = if !pending.is_empty() {
        handle_lines(pending)
    } else if matches!(status, "paused" | "interrupted" | "failed") {
        stop_reason.clone()
    } else {
        String::new()
    };
    let artifacts = if !files.is_empty() {
        files
            .iter()
            .filter(|file| file.status != "unchanged")
            .map(|file| format!("{} {}", file.status, file.path))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        recap["recap"]["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let verification = if status.is_empty() {
        "No verified state recorded.".to_string()
    } else {
        format!("No verification result was recorded. Latest Run status: {status}; stop reason: {stop_reason}.")
    };
    normalize(ResumeBriefSections {
        goal,
        done,
        in_progress,
        blocked_on,
        next_step,
        open_questions: question_lines(session_id, events),
        key_decisions: String::new(),
        pending_handles: handle_lines(pending),
        artifacts,
        last_verified_state: verification,
    })
}

impl Daemon {
    pub(super) fn ensure_resume_brief(&self, session_id: &str) -> Result<()> {
        let exists = self.with_reader(|store| Ok(store.resume_brief(session_id)?.is_some()))?;
        if !exists {
            self.refresh_resume_brief(session_id, None, None, &[])?;
        }
        Ok(())
    }

    pub(super) fn refresh_resume_brief(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        run_status: Option<&str>,
        files: &[RunFileInfo],
    ) -> Result<ResumeBriefSections> {
        let run = self.with_reader(|store| {
            let id = match run_id.filter(|id| !id.is_empty()) {
                Some(id) => Some(id.to_string()),
                None => store.last_run(session_id)?.map(|(id, _)| id),
            };
            id.map(|id| store.inspect_exact_run(&id))
                .transpose()
                .map(Option::flatten)
        })?;
        let started_at = run.as_ref().and_then(|value| value["created_at"].as_str());
        let now = Utc::now();
        let events = self.pending_attention.locked().clone();
        let steps = self.pending_steps_snapshot(session_id);
        let pending = pending_handles(session_id, &events, &steps, started_at, now);
        self.with_store(|store| {
            if store.get_session(session_id)?.is_none() || store.session_deleted(session_id)? {
                return Err(RequestFailure::not_found("session not found").into());
            }
            let messages = store.list_messages(session_id)?;
            let plan = store.session_plan(session_id)?;
            let recap = serde_json::to_value(store.latest_recorded_run_recap(session_id)?)?;
            let status = run_status
                .filter(|status| !status.is_empty())
                .or_else(|| run.as_ref().and_then(|value| value["status"].as_str()))
                .unwrap_or("");
            let error = run.as_ref().and_then(|value| value["error"].as_str());
            let sections = build_sections(
                &messages, &plan, status, error, files, &recap, &pending, &events, session_id,
            );
            store.save_resume_brief_generation(session_id, &sections)?;
            Ok(sections)
        })
    }

    pub(super) fn resume_brief_view(
        &self,
        state: &crate::storage::StoredResumeBrief,
        latest_run: Option<&Value>,
        checkpoint_at: Option<&str>,
        events: &[Event],
        steps: &PendingSteps,
        session_id: &str,
        idle_hours: u64,
    ) -> Value {
        let now = Utc::now();
        let run = latest_run;
        let status = run.and_then(|value| value["status"].as_str()).unwrap_or("");
        let run_started_at = run.and_then(|value| value["created_at"].as_str());
        let age_from = if status == "running" {
            run_started_at
        } else {
            run.and_then(|value| value["updated_at"].as_str())
        };
        let run_age = age_seconds(age_from, now);
        let stop_reason = reason(status, run.and_then(|value| value["error"].as_str()));
        let handles = pending_handles(session_id, events, steps, run_started_at, now);
        let mut sections = normalize(
            state
                .correction
                .as_ref()
                .unwrap_or(&state.generated)
                .clone(),
        );
        sections.pending_handles = handle_lines(&handles);
        let idle_seconds = if status == "running" {
            None
        } else {
            idle_age_seconds(
                run.and_then(|value| value["updated_at"].as_str()),
                state.last_viewed_at.as_deref(),
                now,
            )
        };
        let (idle_eligible, compacted_since_view) = brief_eligibility(
            status,
            idle_seconds,
            idle_hours,
            checkpoint_at,
            state.last_viewed_at.as_deref(),
        );
        let idle_threshold = idle_hours.saturating_mul(3600);
        let visible = idle_eligible || compacted_since_view;
        let last_run = run.map(|value| json!({
            "run_id": value["run_id"],
            "status": status,
            "ended_at": if status == "running" { Value::Null } else { value["updated_at"].clone() },
            "age_seconds": run_age,
            "age": age_label(run_age),
            "reason": stop_reason,
        }));
        json!({
            "session_id": session_id,
            "visible": visible,
            "sections": sections,
            "pinned": state.pinned,
            "has_correction": state.correction.is_some(),
            "generated_at": state.generated_at,
            "compacted_since_last_view": compacted_since_view,
            "idle_seconds": idle_seconds,
            "idle_threshold_seconds": idle_threshold,
            "last_run": last_run,
            "pending_handles": handles,
        })
    }

    pub(super) fn update_resume_brief(
        &self,
        session_id: &str,
        sections: Option<ResumeBriefSections>,
        pinned: bool,
    ) -> Result<Value> {
        if session_id.is_empty()
            || session_id.len() > 256
            || session_id.chars().any(char::is_control)
        {
            return Err(RequestFailure::invalid("invalid Session identity").into());
        }
        let sections = sections.map(|mut sections| {
            sections.pending_handles = EMPTY.into();
            normalize(sections)
        });
        if let Some(sections) = &sections {
            let values = [
                &sections.goal,
                &sections.done,
                &sections.in_progress,
                &sections.blocked_on,
                &sections.next_step,
                &sections.open_questions,
                &sections.key_decisions,
                &sections.pending_handles,
                &sections.artifacts,
                &sections.last_verified_state,
            ];
            if values.iter().any(|value| value.len() > MAX_SECTION_BYTES)
                || values.iter().map(|value| value.len()).sum::<usize>() > MAX_BRIEF_BYTES
            {
                return Err(
                    RequestFailure::invalid("resume brief exceeds the section size limit").into(),
                );
            }
        }
        self.with_store(|store| {
            if store.get_session(session_id)?.is_none() || store.session_deleted(session_id)? {
                return Err(RequestFailure::not_found("session not found").into());
            }
            store.set_resume_brief_correction(
                session_id,
                sections.as_ref(),
                pinned && sections.is_some(),
            )?;
            let state = store
                .resume_brief(session_id)?
                .context("resume brief was not saved")?;
            Ok(json!({
                "sections": state.correction.as_ref().unwrap_or(&state.generated),
                "pinned": state.pinned,
                "has_correction": state.correction.is_some(),
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_brief_has_fixed_sections_and_ignores_other_topic_sessions() {
        let messages = vec![
            MessageInfo {
                id: "user-a".into(),
                session_id: "topic-session-a".into(),
                seq: 1,
                role: "user".into(),
                generated_by: None,
                content: "Finish synthetic topic A".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                meta: None,
            },
            MessageInfo {
                id: "assistant-a".into(),
                session_id: "topic-session-a".into(),
                seq: 2,
                role: "assistant".into(),
                generated_by: None,
                content: "Topic A's recorded result".into(),
                created_at: "2026-01-01T00:01:00Z".into(),
                meta: None,
            },
        ];
        let events = vec![
            Event::UserQuestion {
                user_only: false,
                topic_id: Some("topic-a".into()),
                attempt_id: None,
                question_id: "question-a".into(),
                session_id: "topic-session-a".into(),
                question: "Continue topic A?".into(),
                options: Vec::new(),
                questions: Vec::new(),
            },
            Event::UserQuestion {
                user_only: false,
                topic_id: Some("topic-b".into()),
                attempt_id: None,
                question_id: "question-b".into(),
                session_id: "topic-session-b".into(),
                question: "Private question from topic B".into(),
                options: Vec::new(),
                questions: Vec::new(),
            },
        ];
        let run_started = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let pending = pending_handles(
            "topic-session-a",
            &events,
            &PendingSteps {
                prompts: Vec::new(),
                more: false,
            },
            Some(&run_started),
            Utc::now(),
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["id"], "question-a");
        assert!(pending[0]["age_seconds"].as_i64().unwrap() >= 3598);

        let sections = build_sections(
            &messages,
            &[
                PlanItem {
                    content: "Implement topic A".into(),
                    status: "in_progress".into(),
                },
                PlanItem {
                    content: "Verify topic A".into(),
                    status: "pending".into(),
                },
            ],
            "paused",
            None,
            &[],
            &serde_json::json!({}),
            &pending,
            &events,
            "topic-session-a",
        );
        assert_eq!(sections.goal, "Finish synthetic topic A");
        assert_eq!(sections.done, "Topic A's recorded result");
        assert_eq!(sections.in_progress, "Implement topic A");
        assert_eq!(sections.next_step, "Verify topic A");
        assert_eq!(sections.open_questions, "Continue topic A?");
        assert!(!sections.render().contains("Private question from topic B"));
        assert!(sections.render().contains("## Last verified state"));
        assert!(sections.render().contains("None recorded."));
    }

    #[test]
    fn visibility_uses_strict_idle_threshold_or_compaction_since_last_view() {
        let now = Utc::now();
        let viewed = (now - chrono::Duration::hours(2)).to_rfc3339();
        let stale_checkpoint = (now - chrono::Duration::hours(3)).to_rfc3339();
        let new_checkpoint = (now - chrono::Duration::hours(1)).to_rfc3339();
        assert_eq!(
            brief_eligibility("completed", Some(24 * 3600), 24, None, Some(&viewed)),
            (false, false)
        );
        assert_eq!(
            brief_eligibility("completed", Some(24 * 3600 + 1), 24, None, Some(&viewed)),
            (true, false)
        );
        assert_eq!(
            brief_eligibility(
                "completed",
                Some(3600),
                24,
                Some(&new_checkpoint),
                Some(&viewed)
            ),
            (false, true)
        );
        assert_eq!(
            brief_eligibility(
                "completed",
                Some(3600),
                24,
                Some(&stale_checkpoint),
                Some(&viewed)
            ),
            (false, false)
        );
        assert_eq!(
            brief_eligibility("running", Some(48 * 3600), 24, None, Some(&viewed)),
            (false, false)
        );
        assert_eq!(
            brief_eligibility("completed", Some(30 * 3600), 48, None, Some(&viewed)),
            (false, false)
        );
    }

    #[test]
    fn recent_view_resets_idle_age_but_new_run_end_takes_precedence() {
        let now = Utc::now();
        let old_end = (now - chrono::Duration::hours(30)).to_rfc3339();
        let recent_view = (now - chrono::Duration::hours(1)).to_rfc3339();
        let old_view = (now - chrono::Duration::hours(26)).to_rfc3339();
        let new_end = (now - chrono::Duration::hours(2)).to_rfc3339();
        assert!(idle_age_seconds(Some(&old_end), Some(&recent_view), now).unwrap() < 24 * 3600);
        assert!(idle_age_seconds(Some(&old_end), Some(&old_view), now).unwrap() > 24 * 3600);
        assert!(idle_age_seconds(Some(&new_end), Some(&old_view), now).unwrap() < 24 * 3600);
    }
}
