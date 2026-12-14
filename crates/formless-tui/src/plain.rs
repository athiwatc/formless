//! Plain, line-oriented mode for screen readers (SPEC §10.5): no
//! alternate screen, redraws, spinners or borders. New messages and events
//! are printed once, in order, and approvals and questions become plain
//! prompts answered on the next line.

use super::PullTracker;
use crate::client::DaemonClient;
use crate::text::escape_approval_controls;
use anyhow::{Context, Result};
use formless_core::{Config, Paths};
use formless_protocol::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[path = "plain_commands.rs"]
mod templates;

fn docs_lines(input: &str) -> Vec<String> {
    let (topic, text) = formless_core::docs::text_option(input);
    let mut lines = match formless_core::docs::resolve(Some(&topic)) {
        Ok(url) if text => match formless_core::docs::text(Some(&topic)) {
            Ok(body) => {
                let mut out = vec![format!(
                    "Bundled guide (Formless {}).",
                    env!("CARGO_PKG_VERSION")
                )];
                out.extend(body.lines().map(str::to_owned));
                out.push(format!(
                    "Current online copy (may differ from this build): {url}"
                ));
                out
            }
            Err(error) => vec![error.to_string()],
        },
        Ok(url) => vec![format!(
            "Current online copy (may differ from this build): {url}"
        )],
        Err(error) => vec![error.to_string()],
    };
    let topics = formless_core::docs::TOPICS
        .iter()
        .map(|(name, _, what)| format!("{name} ({what})"))
        .collect::<Vec<_>>();
    lines.push(format!("Topics: {}.", topics.join(", ")));
    lines.push("Read bundled Markdown with /docs --text [topic].".into());
    lines
}

pub(super) fn display_text(text: &str) -> String {
    text.chars().flat_map(|c| {
        if c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            c.escape_default().collect::<Vec<_>>()
        } else { vec![c] }
    }).collect()
}

fn invocation_label(id: Option<&str>) -> String {
    id.map(|id| format!(" [{}]", display_text(id)))
        .unwrap_or_default()
}

pub(super) fn progress_diagnostic(fraction: Option<f64>, label: Option<&str>) -> String {
    if fraction.is_none() && label.is_none() {
        return String::new();
    }
    format!(
        " Last progress: {}{}.",
        fraction
            .map(|f| format!("{}%", (f * 100.0).round()))
            .unwrap_or_else(|| "unknown".into()),
        label
            .map(|l| format!(" ({})", display_text(l)))
            .unwrap_or_default()
    )
}

fn retry_announcement(
    reason: &str,
    wait_secs: u64,
    attempt: u32,
    max_attempts: u32,
    interrupt_hint: &str,
) -> String {
    let reason = display_text(reason.trim());
    let mut chars = reason.chars();
    let reason = if let Some(first) = chars.next() {
        let mut sentence = first.to_uppercase().collect::<String>();
        sentence.push_str(chars.as_str());
        sentence
    } else {
        "Provider error".into()
    };
    let reason = if reason
        .chars()
        .last()
        .is_some_and(|c| matches!(c, '.' | '!' | '?'))
    {
        reason
    } else {
        format!("{reason}.")
    };
    let wait = if wait_secs == 1 {
        "1 second".to_string()
    } else {
        format!("{wait_secs} seconds")
    };
    format!("{reason} Retrying in {wait}, attempt {attempt} of {max_attempts}. {interrupt_hint}")
}

fn queued_count_text(count: usize) -> String {
    match count {
        0 => "no messages waiting".into(),
        1 => "1 message waiting".into(),
        n => format!("{n} messages waiting"),
    }
}

/// Stateful, bounded feedback shared with headless stderr. Legacy progress
/// without an invocation ID cannot safely distinguish concurrent calls.
#[derive(Default)]
pub struct LiveFeedback {
    progress: HashMap<(String, String), (Instant, Option<u8>, String)>,
}
impl LiveFeedback {
    pub fn event(&mut self, ev: &Event) -> Option<String> {
        self.event_with_suffix(ev, None)
    }

    fn event_with_suffix(&mut self, ev: &Event, suffix: Option<&str>) -> Option<String> {
        match ev {
            Event::ToolCallFinished {
                run_id,
                invocation_id: Some(id),
                ..
            } => {
                self.progress.remove(&(run_id.clone(), id.clone()));
                None
            }
            Event::InvocationCompleted {
                invocation_id: Some(id),
                ..
            } => {
                self.progress.retain(|(_, invocation), _| invocation != id);
                None
            }
            Event::ToolProgress {
                run_id,
                invocation_id: Some(id),
                tool_name,
                fraction,
                label,
                depth,
                ..
            } if *depth == 0 => {
                let key = (run_id.clone(), id.clone());
                let percent = fraction
                    .filter(|f| f.is_finite())
                    .map(|f| (f.clamp(0.0, 1.0) * 100.0).round() as u8);
                let label = display_text(&label.chars().take(160).collect::<String>());
                let now = Instant::now();
                if let Some((at, old, old_label)) = self.progress.get(&key) {
                    let milestone = percent.is_some_and(|p| {
                        p == 100 && *old != Some(100) || old.is_some_and(|o| p / 25 > o / 25)
                    });
                    if (*old == percent && *old_label == label)
                        || (!milestone && now.duration_since(*at) < Duration::from_secs(2))
                    {
                        return None;
                    }
                } else if self.progress.len() >= 1024 {
                    // Keep existing identities intact; never attribute an unknown
                    // invocation's progress to another invocation with the same name.
                    return None;
                }
                self.progress.insert(key, (now, percent, label.clone()));
                Some(format!(
                    "Tool progress: {}{}: {}{}.",
                    display_text(tool_name),
                    suffix
                        .map(std::borrow::Cow::Borrowed)
                        .unwrap_or_else(|| { std::borrow::Cow::Owned(invocation_label(Some(id))) }),
                    percent.map_or_else(|| "working".into(), |p| format!("{p}%")),
                    if label.is_empty() {
                        String::new()
                    } else {
                        format!(" ({label})")
                    }
                ))
            }
            Event::ProviderRetrying {
                reason,
                wait_secs,
                attempt,
                max_attempts,
                ..
            } => Some(retry_announcement(
                reason,
                *wait_secs,
                *attempt,
                *max_attempts,
                "Ctrl-C interrupts.",
            )),
            Event::PlanUpdated {
                items, plan_state, ..
            } => Some(plan_text(items, plan_state.as_ref())),
            Event::RunRecap { recap, .. } => Some(recap_text(recap)),
            _ => None,
        }
    }
}

/// The plain client needs an audible distinction only for calls that
/// overlap. Preserve the distinction until both lifecycles are announced.
#[derive(Default)]
struct PlainFeedback {
    live: LiveFeedback,
    calls: HashMap<String, PlainCall>,
    next: usize,
}

struct PlainCall {
    run: Option<String>,
    name: String,
    number: usize,
    numbered: bool,
    pending: bool,
}

impl PlainFeedback {
    fn notice(&mut self, ev: &Event, streaming: &mut bool) -> Option<String> {
        let label = self
            .call_number(ev)
            .map_or_else(String::new, |n| format!(" #{n}"));
        let live = self.live.event_with_suffix(ev, Some(&label));
        if matches!(ev, Event::ToolProgress { .. }) {
            live.map(|text| {
                if std::mem::take(streaming) {
                    format!("\n{text}")
                } else {
                    text
                }
            })
        } else {
            format_event(ev, streaming, &label)
        }
    }

    fn discover(
        &mut self,
        id: &str,
        name: &str,
        run: Option<&str>,
        pending: bool,
    ) -> Option<usize> {
        if let Some(call) = self.calls.get_mut(id) {
            call.pending |= pending;
            return call.numbered.then_some(call.number);
        }
        if self.calls.len() >= 1024 {
            return None;
        }
        self.next = self.next.saturating_add(1);
        let mut numbered = false;
        for call in self.calls.values_mut().filter(|call| call.name == name) {
            call.numbered = true;
            numbered = true;
        }
        self.calls.insert(
            id.to_owned(),
            PlainCall {
                run: run.map(str::to_owned),
                name: name.to_owned(),
                number: self.next,
                numbered,
                pending,
            },
        );
        numbered.then_some(self.next)
    }

    fn call_number(&mut self, ev: &Event) -> Option<usize> {
        match ev {
            Event::ToolCallStarted {
                invocation_id: Some(id),
                tool_name,
                run_id,
                depth: 0,
                ..
            }
            | Event::ToolProgress {
                invocation_id: Some(id),
                tool_name,
                run_id,
                depth: 0,
                ..
            } => self.discover(id, tool_name, Some(run_id), false),
            Event::InvocationPending {
                invocation_id: Some(id),
                tool_name,
                run_id,
                ..
            } => self.discover(id, tool_name, Some(run_id), true),
            Event::InvocationStalled {
                invocation_id: Some(id),
                tool_name,
                ..
            } => self.discover(id, tool_name, None, true),
            Event::ToolCallFinished {
                invocation_id: Some(id),
                ..
            } => {
                let call = self.calls.get(id)?;
                let label = call.numbered.then_some(call.number);
                if !call.pending {
                    self.calls.remove(id);
                }
                label
            }
            Event::InvocationCompleted {
                invocation_id: Some(id),
                ..
            } => self
                .calls
                .remove(id)
                .and_then(|call| call.numbered.then_some(call.number)),
            Event::RunFinished { run_id, .. } | Event::RunPaused { run_id, .. } => {
                self.calls
                    .retain(|_, call| call.pending || call.run.as_deref() != Some(run_id));
                None
            }
            _ => None,
        }
    }
}

pub fn plan_text(items: &[PlanItem], state: Option<&PlanState>) -> String {
    let done = items.iter().filter(|i| i.status == "completed").count();
    let current = items
        .iter()
        .find(|i| i.status == "in_progress")
        .map(|i| format!(" Current: {}.", display_text(&i.content)))
        .unwrap_or_default();
    let lifecycle = state
        .map(|s| {
            format!(
                "{}{}{}",
                s.run_status
                    .as_deref()
                    .map(|v| format!("; {}", display_text(v)))
                    .unwrap_or_default(),
                if s.previous_task {
                    "; previous task"
                } else {
                    ""
                },
                if s.origin.is_empty() {
                    String::new()
                } else {
                    format!("; {}", display_text(&s.origin))
                }
            )
        })
        .unwrap_or_default();
    format!("Plan: {done}/{} done{lifecycle}.{current}", items.len())
}

pub fn recap_text(recap: &RunRecap) -> String {
    let finished = recap
        .total_calls
        .and_then(|total| total.checked_sub(recap.unfinished_calls))
        .filter(|count| *count >= 0)
        .map_or_else(|| "unknown".into(), |count| count.to_string());
    let mut text = format!("What I did: status {}; {} steps; {} ms; {} total calls; {finished} finished calls; {} unfinished calls; {} steering message(s).", if recap.status.is_empty() { "unknown (legacy)".into() } else { display_text(&recap.status) }, recap.steps, recap.duration_ms, recap.total_calls.map_or_else(|| "unknown".into(), |n| n.to_string()), recap.unfinished_calls, recap.steered);
    for (title, values) in [
        ("Used", &recap.used),
        ("Built", &recap.built),
        ("Files", &recap.files),
    ] {
        text.push_str(&format!(
            "\n{title}: {}",
            if values.is_empty() {
                "none recorded".into()
            } else {
                values
                    .iter()
                    .map(|v| display_text(v))
                    .collect::<Vec<_>>()
                    .join("; ")
            }
        ));
    }
    text.push_str("\nCoverage: tracked paths only.");
    if recap.untracked_writes_possible {
        text.push(' ');
        text.push_str(super::RUN_FILES_CAVEAT);
    }
    text
}

/// Full path identities and diffs, rather than the abbreviated live notice.
pub fn files_result_text(result: &serde_json::Value) -> Result<String> {
    let files: Vec<RunFileInfo> = serde_json::from_value(result["files"].clone())?;
    let mut text = format!(
        "Run {}. Tracked paths only.",
        display_text(result["run_id"].as_str().unwrap_or("unknown"))
    );
    for file in files {
        text.push_str(&format!(
            "\n{}: {} (restorable: {})",
            display_text(&file.path),
            display_text(&file.status),
            file.revertible
        ));
        if let Some(reason) = file.revert_reason {
            text.push_str(&format!("; {}", display_text(&reason)));
        }
        if let Some(diff) = file.diff {
            text.push_str(&format!(
                "\n{}",
                diff.lines()
                    .map(display_text)
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
        }
    }
    if result["untracked_writes_possible"]
        .as_bool()
        .unwrap_or(false)
    {
        text.push(' ');
        text.push_str(super::RUN_FILES_CAVEAT);
    }
    Ok(text)
}

pub fn rewind_result_text(result: &serde_json::Value) -> String {
    let mut text = String::from("Rewind result:");
    for path in result["restored"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str())
    {
        text.push_str(&format!("\nRestored: {}", display_text(path)));
    }
    for item in result["skipped"].as_array().into_iter().flatten() {
        text.push_str(&format!(
            "\nNot restored: {} ({})",
            display_text(item["path"].as_str().unwrap_or("unknown")),
            display_text(item["reason"].as_str().unwrap_or("unknown"))
        ));
    }
    text
}

#[derive(Default)]
struct EventBacklog {
    messages: VecDeque<ServerMessage>,
    bytes: usize,
}
impl EventBacklog {
    fn push(&mut self, message: ServerMessage) -> Result<()> {
        let bytes = serde_json::to_vec(&message)?.len();
        anyhow::ensure!(self.messages.len() < 4096 && self.bytes.saturating_add(bytes) <= 4 * 1024 * 1024, "plain event backlog exceeded 4096 messages or 4 MiB; reconnect to resynchronize (events were not silently discarded)");
        self.bytes += bytes;
        self.messages.push_back(message);
        Ok(())
    }
    fn pop(&mut self) -> Option<ServerMessage> {
        let message = self.messages.pop_front()?;
        self.bytes = self
            .bytes
            .saturating_sub(serde_json::to_vec(&message).map_or(0, |v| v.len()));
        Some(message)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct UnfinishedRun {
    run_id: String,
    status: String,
    error: String,
}
impl UnfinishedRun {
    fn from_value(value: &serde_json::Value) -> Option<Self> {
        let status = value["status"].as_str()?;
        if !matches!(status, "paused" | "interrupted") {
            return None;
        }
        let raw = value["error"].as_str().unwrap_or_default();
        let mut error = display_text(&raw.chars().take(2048).collect::<String>());
        if raw.chars().count() > 2048 {
            error.push_str("… [reason truncated]");
        }
        Some(Self {
            run_id: value["run_id"].as_str().unwrap_or_default().into(),
            status: status.into(),
            error,
        })
    }
    fn text(&self) -> String {
        let reason = if self.error.is_empty() {
            String::new()
        } else {
            format!(": {}", self.error)
        };
        format!(
            "Run {}{reason}\nResume this Session by pressing Enter on an empty line in plain mode, or in the TUI/web, after reviewing the cause.",
            self.status
        )
    }
}

/// Persisted pause reason for human attach views. It does not invent a live
/// event, a current provider request or an explanation missing from storage.
pub fn unfinished_run_text(value: &serde_json::Value) -> Option<String> {
    UnfinishedRun::from_value(value).map(|run| run.text())
}

/// Snapshot replies are accepted only if no live Run/plan event has arrived
/// since the request. An older terminal event cannot replace a newer Run.
#[derive(Default)]
struct RunState {
    step_revision: u64,
    generation: u64,
    running: bool,
    run_id: Option<String>,
    recap: Option<RecordedRunRecap>,
    plan: Vec<PlanItem>,
    plan_state: Option<PlanState>,
    unfinished: Option<UnfinishedRun>,
}
impl RunState {
    fn accept(&mut self, event: &Event) -> bool {
        match event {
            Event::StepPending { .. } | Event::StepResolved { .. } => {
                self.step_revision = self.step_revision.wrapping_add(1);
            }
            Event::RunStarted { run_id, .. } => {
                self.generation = self.generation.wrapping_add(1);
                self.running = true;
                self.run_id = Some(run_id.clone());
                self.recap = None;
                self.unfinished = None;
            }
            Event::RunRecap { run_id, recap, .. } => {
                if self.run_id.as_ref().is_some_and(|id| id != run_id)
                    || self.recap.as_ref().is_some_and(|r| r.run_id == *run_id)
                {
                    return false;
                }
                self.generation = self.generation.wrapping_add(1);
                self.recap = Some(RecordedRunRecap {
                    run_id: run_id.clone(),
                    recap: recap.clone(),
                });
            }
            Event::PlanUpdated {
                items, plan_state, ..
            } => {
                if plan_state.as_ref().is_some_and(|s| {
                    !s.previous_task
                        && s.run_id
                            .as_ref()
                            .zip(self.run_id.as_ref())
                            .is_some_and(|(a, b)| a != b)
                }) {
                    return false;
                }
                self.generation = self.generation.wrapping_add(1);
                self.plan = items.clone();
                self.plan_state = plan_state.clone();
            }
            Event::RunPaused { run_id, error, .. } => {
                if self.run_id.as_ref().is_some_and(|id| id != run_id) {
                    return false;
                }
                self.generation = self.generation.wrapping_add(1);
                self.running = false;
                self.unfinished = UnfinishedRun::from_value(
                    &serde_json::json!({"run_id":run_id,"status":"paused","error":error}),
                );
            }
            Event::RunFinished { run_id, status, .. } => {
                if self.run_id.as_ref().is_some_and(|id| id != run_id) {
                    return false;
                }
                self.generation = self.generation.wrapping_add(1);
                self.running = false;
                match status.as_str() {
                    "interrupted" => {
                        self.unfinished = Some(UnfinishedRun {
                            run_id: run_id.clone(),
                            status: status.clone(),
                            error: String::new(),
                        });
                    }
                    "paused" => {
                        if self.unfinished.is_none() {
                            self.unfinished = Some(UnfinishedRun {
                                run_id: run_id.clone(),
                                status: status.clone(),
                                error: String::new(),
                            });
                        }
                    }
                    _ => self.unfinished = None,
                }
            }
            _ => {}
        }
        true
    }
    fn snapshot(
        &mut self,
        generation: u64,
        value: &serde_json::Value,
        explicit: bool,
    ) -> Vec<String> {
        if self.generation != generation {
            return if explicit {
                self.recap
                    .as_ref()
                    .map(|r| vec![recap_text(&r.recap)])
                    .unwrap_or_else(|| vec!["No recorded recap for the latest Run.".into()])
            } else {
                Vec::new()
            };
        }
        let mut lines = Vec::new();
        if let Some(running) = value["running"].as_bool() {
            self.running = running;
        }
        self.run_id = value["latest_run"]["run_id"].as_str().map(str::to_owned);
        if !explicit {
            let unfinished = if self.running {
                None
            } else {
                UnfinishedRun::from_value(&value["unfinished_run"])
            };
            if unfinished != self.unfinished {
                if let Some(run) = &unfinished {
                    lines.push(run.text());
                }
            }
            self.unfinished = unfinished;
        }
        if let Ok(items) = serde_json::from_value::<Vec<PlanItem>>(value["plan"].clone()) {
            let state = serde_json::from_value::<PlanState>(value["plan_state"].clone()).ok();
            if !explicit && !items.is_empty() && (self.plan != items || self.plan_state != state) {
                lines.push(plan_text(&items, state.as_ref()));
            }
            self.plan = items;
            self.plan_state = state;
        }
        let recap = serde_json::from_value::<RecordedRunRecap>(value["last_recap"].clone()).ok();
        if let Some(recorded) = &recap {
            if explicit || self.recap.as_ref() != Some(recorded) {
                lines.push(recap_text(&recorded.recap));
            }
        } else if explicit {
            lines.push("No recorded recap for the latest Run.".into());
        }
        self.recap = recap;
        lines
    }
}

type PendingSnapshots = HashMap<u64, (String, u64, bool, u64)>;

fn request_session_snapshot(
    client: &DaemonClient,
    snapshots: &mut PendingSnapshots,
    session_id: &str,
    state: &RunState,
    explicit: bool,
) -> u64 {
    let request_id = client.send(Request::GetSession {
        id: session_id.to_owned(),
    });
    snapshots.insert(
        request_id,
        (
            session_id.to_owned(),
            state.generation,
            explicit,
            state.step_revision,
        ),
    );
    request_id
}

fn apply_snapshot_response(
    snapshots: &mut PendingSnapshots,
    request_id: u64,
    selected_session_id: &str,
    ok: bool,
    result: Option<&serde_json::Value>,
    state: &mut RunState,
) -> Vec<String> {
    let Some((snapshot_session_id, generation, explicit, _)) = snapshots.remove(&request_id) else {
        return Vec::new();
    };
    if !ok || snapshot_session_id != selected_session_id {
        return Vec::new();
    }
    result
        .map(|result| state.snapshot(generation, result, explicit))
        .unwrap_or_default()
}

fn switch_plain_session(
    client: &DaemonClient,
    session: &mut SessionInfo,
    selected: SessionInfo,
    state: &mut RunState,
    feedback: &mut PlainFeedback,
    snapshots: &mut PendingSnapshots,
    prompts: &mut VecDeque<Prompt>,
) -> u64 {
    if selected.id != session.id {
        prompts.retain(|prompt| !matches!(prompt, Prompt::Step { .. }));
    }
    *session = selected;
    *state = RunState::default();
    *feedback = PlainFeedback::default();
    client.send(Request::Subscribe {
        sessions: Some(vec![session.id.clone()]),
        deltas: true,
        client: Some("TUI (plain)".into()),
        step_review_session: Some(session.id.clone()),
    });
    request_session_snapshot(client, snapshots, &session.id, state, false)
}

fn wait_response(
    rx: &mpsc::Receiver<ServerMessage>,
    sends: &std::cell::RefCell<crate::client::SendTracker>,
    backlog: &std::cell::RefCell<EventBacklog>,
    id: u64,
) -> Result<serde_json::Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let message = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
        if let ServerMessage::Response {
            id: rid,
            ok,
            result,
            error,
        } = &message
        {
            sends.borrow_mut().answered(*rid);
            if *rid == id {
                return if *ok {
                    Ok(result.clone().unwrap_or_default())
                } else {
                    Err(anyhow::anyhow!(error.clone().unwrap_or_default()))
                };
            }
        }
        backlog.borrow_mut().push(message)?;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApprovalKind {
    Tool,
    Other,
    Promotion,
}

/// Something waiting for the user's next line.
enum Prompt {
    Step {
        id: String,
        complete: bool,
    },
    Approval {
        id: String,
        kind: ApprovalKind,
        path_options: Vec<PathOption>,
    },
    Question {
        id: String,
        questions: Vec<Question>,
        answers: Vec<QuestionAnswer>,
    },
}

/// Widen only to a unique daemon-offered choice for every path.
fn plain_approval_paths(
    options: &[PathOption],
    kind: &str,
) -> Option<std::collections::BTreeMap<String, String>> {
    if options.is_empty() || !matches!(kind, "folder" | "repo" | "project") {
        return None;
    }
    options
        .iter()
        .map(|option| {
            let mut matching = option
                .choices
                .iter()
                .skip(1)
                .filter(|choice| choice.kind == kind);
            let selected = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            Some((option.capability.clone(), selected.path.clone()))
        })
        .collect()
}

/// Never suggest a wider reply the parser would reject for this combination.
fn plain_scope_hint(options: &[PathOption]) -> Option<String> {
    if !options.iter().any(|option| option.choices.len() > 1) {
        return None;
    }
    let example = ["folder", "repo", "project"]
        .into_iter()
        .find(|kind| plain_approval_paths(options, kind).is_some());
    Some(match example {
        Some(kind) => format!("To widen every listed path, add a scope offered for all paths after y, s or h, for example y {kind}."),
        None => "There is no wider scope common to all paths. Reply without a scope to keep the exact paths.".into(),
    })
}

/// Submission and application are distinct: an open prompt may have been
/// cancelled or answered by another client before this request is processed.
enum PendingReply {
    Step { id: String, action: &'static str },
    Approval(bool),
    Promotion,
    Question,
}
fn plain_approval_reply(
    id: &str,
    kind: ApprovalKind,
    options: &[PathOption],
    text: &str,
) -> Result<(Request, PendingReply), &'static str> {
    let answer = text.trim().to_ascii_lowercase();
    if kind == ApprovalKind::Promotion {
        let approved = match answer.as_str() {
            "y" | "yes" => true,
            "n" | "no" => false,
            _ => return Err("Type y to promote or n to deny."),
        };
        return Ok((
            Request::PromotionDecision {
                promotion_id: id.into(),
                approved,
            },
            PendingReply::Promotion,
        ));
    }
    let remember_denial = answer == "always deny";
    if remember_denial && kind != ApprovalKind::Tool {
        return Err("This request can only be denied once. Type n to deny it.");
    }
    let (mode, path_kind) = if remember_denial {
        ("n", None)
    } else {
        answer
            .split_once(' ')
            .map_or((answer.as_str(), None), |(mode, kind)| {
                (mode, Some(kind.trim()))
            })
    };
    let (approved, scope) = match mode {
        "y" | "yes" => (true, ApprovalScope::Always),
        "o" | "once" => (true, ApprovalScope::Once),
        "s" | "session" => (true, ApprovalScope::Session),
        "h" | "hour" => (true, ApprovalScope::Hour),
        "n" | "no" => (false, ApprovalScope::Always),
        _ if kind == ApprovalKind::Tool => return Err("Type y, o, s, h, n, or always deny."),
        _ => return Err("Type y, o, s, h or n."),
    };
    let paths = match path_kind {
        None => Default::default(),
        Some(_) if !approved || scope == ApprovalScope::Once => return Err("Wider paths require y, s or h."),
        Some(kind) => plain_approval_paths(options, kind).ok_or("Choose a scope offered for every path, or reply without a scope to keep the exact paths.")?,
    };
    Ok((
        Request::ApprovalDecision {
            approval_id: id.into(),
            approved,
            scope,
            paths,
            remember_denial,
        },
        PendingReply::Approval(approved),
    ))
}

#[derive(Default)]
struct ReplyAcks(HashMap<u64, PendingReply>);
impl ReplyAcks {
    fn has_room(&self) -> bool {
        self.0.len() < 128
    }
    fn step_sent(&self, step_id: &str) -> bool {
        self.0
            .values()
            .any(|reply| matches!(reply, PendingReply::Step { id, .. } if id == step_id))
    }
    fn insert(&mut self, request: u64, reply: PendingReply) {
        self.0.insert(request, reply);
    }
    fn response(
        &mut self,
        request: u64,
        ok: bool,
        result: Option<&serde_json::Value>,
        error: Option<&str>,
    ) -> Option<String> {
        let reply = self.0.remove(&request)?;
        let (kind, field) = match &reply {
            PendingReply::Step { .. } => ("Step decision", "action"),
            PendingReply::Approval(_) => ("Approval decision", "resolved"),
            PendingReply::Promotion => ("Promotion decision", "resolved"),
            PendingReply::Question => ("Answer", "answered"),
        };
        let accepted = match &reply {
            PendingReply::Step { id, action } => result.is_some_and(|v| {
                v["step_id"].as_str() == Some(id.as_str()) && v["action"].as_str() == Some(*action)
            }),
            _ => result.and_then(|v| v[field].as_bool()) == Some(true),
        };
        Some(if !ok {
            format!(
                "{kind} was not applied: {}",
                display_text(error.unwrap_or("request failed"))
            )
        } else if accepted {
            match reply {
                PendingReply::Approval(true) => "Approved.".into(),
                PendingReply::Approval(false) => "Denied.".into(),
                PendingReply::Promotion => "Promotion decision accepted.".into(),
                PendingReply::Question => "Answered.".into(),
                PendingReply::Step { .. } => {
                    "Step decision accepted. This is not a Tool execution receipt.".into()
                }
            }
        } else {
            format!("{kind} was not applied: the prompt was already closed, cancelled, or resolved elsewhere.")
        })
    }
}

fn remove_resolved_prompt(prompts: &mut VecDeque<Prompt>, ev: &Event) {
    prompts.retain(|prompt| !match (prompt, ev) {
        (
            Prompt::Approval {
                id,
                kind: ApprovalKind::Promotion,
                ..
            },
            Event::PromotionApprovalResolved { promotion_id },
        ) => id == promotion_id,
        (
            Prompt::Approval {
                id,
                kind: ApprovalKind::Tool | ApprovalKind::Other,
                ..
            },
            Event::ApprovalAnswered { approval_id, .. },
        ) => id == approval_id,
        (
            Prompt::Approval {
                id,
                kind: ApprovalKind::Tool | ApprovalKind::Other,
                ..
            },
            Event::ApprovalClosed { approval_id },
        ) => id == approval_id,
        (Prompt::Step { id, .. }, Event::StepResolved { step_id, .. }) => id == step_id,
        (Prompt::Question { id, .. }, Event::UserQuestionClosed { question_id, .. }) => {
            id == question_id
        }
        _ => false,
    });
}

const STEP_REPLIES: &str = "Press Enter or type continue, edit <JSON object>, skip, or all (continue and turn off Step mode for this Session). /stop interrupts the Run.";
const STEP_PREVIEW_REPLIES: &str =
    "Incomplete preview: type skip or /stop. Continue, edit and all require complete arguments.";

fn step_text(name: &str, arguments: &str, index: usize, count: usize, complete: bool) -> String {
    format!(
        "Step {} of {}: Tool {} with arguments {}. {}",
        index.saturating_add(1),
        count,
        display_text(name),
        display_text(arguments),
        if complete {
            STEP_REPLIES
        } else {
            STEP_PREVIEW_REPLIES
        }
    )
}

fn queue_step(prompts: &mut VecDeque<Prompt>, step_id: &str, complete: bool) -> bool {
    if let Some(Prompt::Step {
        complete: prior, ..
    }) = prompts
        .iter_mut()
        .find(|p| matches!(p, Prompt::Step { id, .. } if id == step_id))
    {
        // A live event has the full arguments; never downgrade it to a preview.
        *prior |= complete;
        return false;
    }
    prompts.push_back(Prompt::Step {
        id: step_id.to_owned(),
        complete,
    });
    true
}

fn restore_plain_steps(
    prompts: &mut VecDeque<Prompt>,
    session_id: &str,
    result: &serde_json::Value,
    requested_revision: u64,
    current_revision: u64,
) -> Vec<String> {
    // An older GetSession must not re-open an already resolved prompt.
    if requested_revision != current_revision {
        return vec![];
    }
    let Ok(inventory) = serde_json::from_value::<PendingSteps>(result["pending_steps"].clone())
    else {
        return vec![];
    };
    let mut notices = Vec::new();
    for step in inventory.prompts.into_iter().take(MAX_PENDING_STEPS) {
        if step.session_id != session_id
            || step.step_id.is_empty()
            || step.index >= step.count
            || step.arguments_preview.len() > STEP_PREVIEW_BYTES
            || step.arguments_preview.len() > step.arguments_bytes
        {
            continue;
        }
        let complete = step.arguments_preview.len() == step.arguments_bytes;
        if queue_step(prompts, &step.step_id, complete) {
            notices.push(format!(
                "Restored {}",
                step_text(
                    &step.tool_name,
                    &step.arguments_preview,
                    step.index,
                    step.count,
                    complete
                )
            ));
        }
    }
    notices
}

fn parse_step_reply(text: &str, complete: bool) -> Option<(&'static str, Option<String>)> {
    match text.trim() {
        "skip" => Some(("skip", None)),
        _ if !complete => None,
        "" | "continue" | "c" => Some(("continue", None)),
        "all" | "a" => Some(("all", None)),
        text => {
            let (command, arguments) = text.split_once(char::is_whitespace)?;
            if !matches!(command, "edit" | "e") {
                return None;
            }
            let arguments = arguments.trim();
            serde_json::from_str::<serde_json::Value>(arguments)
                .ok()?
                .is_object()
                .then(|| ("edit", Some(arguments.to_owned())))
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum GapRefresh {
    Usage,
    Invocations,
}

fn gap_requests(ev: &Event) -> Vec<(GapRefresh, Request)> {
    let mut requests = Vec::new();
    if let Event::DeltasDropped {
        session_id, kinds, ..
    } = ev
    {
        if kinds.contains(&DroppedEventKind::RunUsage) && !session_id.is_empty() {
            requests.push((
                GapRefresh::Usage,
                Request::SessionUsage {
                    session_id: session_id.clone(),
                },
            ));
        }
        if kinds.contains(&DroppedEventKind::InvocationActivity) {
            requests.push((GapRefresh::Invocations, Request::ListInvocations));
        }
    }
    requests
}

fn gap_result(kind: GapRefresh, result: &serde_json::Value) -> String {
    match kind {
        GapRefresh::Usage => {
            match serde_json::from_value::<UsageInfo>(result["last_run"].clone()) {
                Ok(usage) => format!("Recorded usage: {}.", crate::usage_text(&usage)),
                Err(_) => "No recorded Run usage is available yet.".into(),
            }
        }
        GapRefresh::Invocations => {
            match serde_json::from_value::<Vec<InvocationInfo>>(result.clone()) {
                Ok(list) => format!(
                    "Recorded tools: {} running, {} stalled.",
                    list.len(),
                    list.iter().filter(|i| i.stalled).count()
                ),
                Err(_) => "Recorded tool activity could not be refreshed.".into(),
            }
        }
    }
}

/// The printed form of an event, if it has one. `streaming` says whether
/// the answer is mid-stream (deltas are printed as they come).
pub(crate) fn format_event(ev: &Event, streaming: &mut bool, call_label: &str) -> Option<String> {
    let end_stream = |streaming: &mut bool| {
        if std::mem::take(streaming) {
            "\n"
        } else {
            ""
        }
    };
    Some(match ev {
        Event::RunStarted { .. } => "Working…".into(),
        Event::MessageDelta { delta, .. } => {
            let lead = if *streaming { "" } else { "Formless: " };
            *streaming = true;
            return Some(format!("{lead}{delta}"));
        }
        Event::MessageComplete { .. } => {
            return (*streaming).then(|| end_stream(streaming).to_string());
        }
        Event::MessageAppended { message, .. }
            if message.role == "assistant"
                && message.meta.as_deref().and_then(|meta| serde_json::from_str::<serde_json::Value>(meta).ok())
                    .is_some_and(|meta| meta["harness"].is_string()) =>
        {
            format!("{}Formless: {}", end_stream(streaming), message.content)
        }
        // Scripted output is never silently wrong (#1096).
        Event::DeltasDropped { .. } => {
            eprintln!("\n[display fell behind: live text, reasoning or progress updates were skipped; final answers remain in the transcript; recorded usage and tool activity are refreshed when affected]");
            return None;
        }
        Event::ToolCallStarted {
            tool_name, depth, ..
        } if *depth == 0 => format!("{}Tool started: {tool_name}{}.", end_stream(streaming), call_label),
        Event::ToolCallFinished { tool_name, ok, .. } => format!(
            "Tool {}: {tool_name}{}.",
            if *ok { "finished" } else { "failed" }, call_label
        ),
        Event::StepPending {tool_name,arguments,index,count,..} => format!(
            "{}{}",end_stream(streaming),step_text(tool_name,arguments,*index,*count,true)
        ),
        Event::ModelPullProgress {
            model,
            requested_model,
            status,
            completed,
            total,
            done,
            error,
            pull_id,
            provider,
            expected_size,
            warning,
            ..
        } => {
            let progress = match (completed, total) {
                (Some(completed), Some(total)) if *total > 0 => {
                    format!(" {}% ({} / {} bytes)", completed * 100 / total, completed, total)
                }
                _ => String::new(),
            };
            let expected = expected_size
                .map(|size| format!("; expected size {size} bytes"))
                .unwrap_or_default();
            let warning = warning
                .as_ref()
                .map(|warning| format!("; warning: {warning}"))
                .unwrap_or_default();
            if *done {
                match (status.as_str(), error.as_deref()) {
                    ("success", None) => format!("{}Pulled {model}; select it with /model.", end_stream(streaming)),
                    ("incomplete", Some(error)) => {
                        let provider = provider
                            .as_deref()
                            .filter(|name| *name != formless_core::config::DEFAULT_PROVIDER)
                            .map(|name| format!(" --provider {name}"))
                            .unwrap_or_default();
                        format!("{}Pull for {model} is incomplete: {error}; rerun `/pull {}{provider}` to resume.", end_stream(streaming), requested_model.as_deref().unwrap_or(model))
                    }
                    (_, Some(error)) => format!("{}Pull for {model} failed: {error}.", end_stream(streaming)),
                    _ => format!("{}Pull for {model} ended in state {status}.", end_stream(streaming)),
                }
            } else {
                let id = pull_id
                    .as_ref()
                    .map(|id| format!(" [{id}]"))
                    .unwrap_or_default();
                format!("{}Pull{id} {model}: {status}{progress}{expected}{warning}", end_stream(streaming))
            }
        }
        // A paused Run was already reported by RunPaused.
        Event::RunFinished { status, .. } if status == "paused" => return None,
        Event::RunFinished { status, .. } => {
            format!("{}Run {status}.", end_stream(streaming))
        }
        Event::RunPaused {
            error, explained, ..
        } => {
            let msg = explained
                .as_ref()
                .map_or(error.as_str(), |x| x.message.as_str());
            let next = explained
                .as_ref()
                .and_then(|x| x.action.as_ref())
                .map(|a| format!(" Next: {a}."))
                .unwrap_or_default();
            format!("{}Run paused: {msg}{next}", end_stream(streaming))
        }
        Event::Note { text, .. } => format!("Note: {text}"),
        Event::RunFilesChanged {
            files,
            untracked_writes_possible,
            ..
        } => format!(
            "{}{}",
            end_stream(streaming),
            super::run_files_text(files, *untracked_writes_possible)
        ),
        Event::RunRecap { recap, .. } => format!("{}{}", end_stream(streaming), recap_text(recap)),
        Event::PlanUpdated { items, plan_state, .. } => format!("{}{}", end_stream(streaming), plan_text(items, plan_state.as_ref())),
        Event::RunToolChanges { changes, .. } => format!("{}.", super::tool_changes_text(changes)),
        Event::CompactionNotice { .. } => "Note: the conversation was compacted.".into(),
        Event::ApprovalRequested {
            context,
            tool_name,
            tool_id,
            capabilities,
            path_options,
            detail,
            ..
        } => {
            let what = match detail {
                Some(d) => d.clone(),
                None => format!(
                    "Tool {tool_name} wants: {}",
                    if capabilities.is_empty() {
                        "no capabilities".to_string()
                    } else {
                        capabilities
                            .iter()
                            .map(|c| format!("{c} ({})", crate::ui::explain_capability(c)))
                            .collect::<Vec<_>>()
                            .join("; ")
                    }
                ),
            };
            let mut evidence = context
                .as_ref()
                .map(formless_protocol::approval_context_lines)
                .unwrap_or_default();
            for capability in capabilities {
                if let Some(warning) = formless_protocol::sensitive_read_warning(capability) {
                    evidence.push(format!("⚠ {capability}: {warning}"));
                }
            }
            for option in path_options {
                for choice in option.choices.iter().skip(1) {
                    evidence.push(format!("{} offers {} scope: {}", option.capability, choice.kind, choice.path));
                }
            }
            if let Some(hint) = plain_scope_hint(path_options) {
                evidence.push(hint);
            }
            let evidence = evidence.join("\n");
            let what = if evidence.is_empty() {
                what
            } else {
                format!("{what}\n{evidence}")
            };
            let what = escape_approval_controls(&what);
            let denial = if tool_id.is_some() {
                "n or N to deny once, or type always deny to remember the denial"
            } else {
                "or n to deny this request"
            };
            format!(
                "{}Approval needed. {what}. Type y to always allow, o for this once, s for this Session, h for an hour, {denial}.",
                end_stream(streaming)
            )
        }
        Event::PromotionApprovalRequested {
            tool_name, reason, ..
        } => format!(
            "{}Promotion of {} needs approval: {reason}. Type y to approve or n to deny.",
            end_stream(streaming), escape_approval_controls(tool_name)
        ),
        Event::ApprovalClosed { .. } => format!("{}Approval prompt closed.", end_stream(streaming)),
        Event::PromotionApprovalResolved { .. } => {
            "The promotion approval prompt was resolved.".into()
        }
        // The partial answer printed so far is void: say so on its own
        // line, so the re-sent answer never reads as its continuation (#890).
        Event::StreamRestarted { .. } => format!(
            "{}[The provider connection dropped; the answer starts again below.]",
            end_stream(streaming)
        ),
        Event::ProviderStalled { idle_secs, .. } => format!(
            "{}Note: the model has sent nothing for {idle_secs} s. /stop stops the Run.",
            end_stream(streaming)
        ),
        Event::ProviderRetrying {
            reason,
            wait_secs,
            attempt,
            max_attempts,
            ..
        } => format!(
            "{}{}",
            end_stream(streaming),
            retry_announcement(reason, *wait_secs, *attempt, *max_attempts, "/stop gives up.")
        ),
        Event::QueueChanged { queued, .. } => format!(
            "{}Queue changed: {}.",
            end_stream(streaming),
            queued_count_text(queued.len())
        ),
        Event::InvocationStalled {
            tool_name,
            last_fraction,
            last_label,
            silent_secs,
            ..
        } => format!(
            "{}Note: Tool {tool_name}{} has shown no advancing progress or activity for {silent_secs} s; it keeps running.{}",
            end_stream(streaming), call_label, progress_diagnostic(*last_fraction, last_label.as_deref())
        ),
        Event::InvocationCompleted { tool_name, ok, .. } => format!(
            "{}Background Tool {tool_name}{} {}.",
            end_stream(streaming), call_label,
            if *ok { "finished" } else { "failed" }
        ),
        Event::InvocationPending { tool_name, handle, .. } => format!("{}Tool {tool_name}{} continues in the background ({}).", end_stream(streaming), call_label, display_text(handle)),
        // Stateful progress is printed by LiveFeedback. Reasoning, activity,
        // usage, settings and subscription chatter stay out of line mode.
        // A new event lands here by default: decide whether it belongs.
        _ => return None,
    })
}

fn plain_pull_request(
    arguments: &str,
    active_pull_id: Option<&str>,
) -> std::result::Result<Request, String> {
    let parts = arguments.split_whitespace().collect::<Vec<_>>();
    if parts.first() == Some(&"cancel") {
        let pull_id = parts.get(1).copied().or(active_pull_id);
        if parts.len() > 2 || pull_id.is_none() {
            return Err("usage: /pull cancel [PULL_ID]".into());
        }
        return Ok(Request::CancelOllamaPull {
            pull_id: pull_id.unwrap().to_string(),
        });
    }
    let Some(model) = parts.first() else {
        return Err("usage: /pull MODEL [--provider NAME]".into());
    };
    let provider = match parts.as_slice() {
        [_] => None,
        [_, "--provider", provider] => Some((*provider).to_string()),
        _ => return Err("usage: /pull MODEL [--provider NAME]".into()),
    };
    Ok(Request::OllamaPull {
        model: (*model).to_string(),
        provider,
    })
}

fn plain_pull_jobs_supported(result: &serde_json::Value) -> bool {
    result["features"].as_array().is_some_and(|features| {
        features
            .iter()
            .any(|feature| feature.as_str() == Some(formless_protocol::OLLAMA_PULL_JOBS_FEATURE))
    })
}

fn dispatch_plain_pull<T>(
    arguments: &str,
    active_pull_id: Option<&str>,
    send: impl FnOnce(Request) -> T,
) -> std::result::Result<T, String> {
    plain_pull_request(arguments, active_pull_id).map(send)
}

const PLAIN_CONTROL_HELP: &str = "Run controls: /retry [--model MODEL], /limit N|off, /good [comment], /bad [comment], /unrate and /queue (list queued messages). Retry does not undo Tool effects and may repeat them. Enter on an empty line resumes a paused or interrupted Run.";

#[derive(Debug, PartialEq, Eq)]
enum PlainCommand {
    Retry {
        model: Option<String>,
    },
    Limit {
        max_steps: Option<u32>,
    },
    Rate {
        rating: String,
        comment: Option<String>,
    },
    Queue,
}

fn parse_plain_command(text: &str) -> Option<Result<PlainCommand, &'static str>> {
    let boundary = text.find(char::is_whitespace).unwrap_or(text.len());
    let (name, raw_args) = text.split_at(boundary);
    let args = raw_args.trim();
    match name {
        "/retry" => {
            let mut words = args.split_whitespace();
            let model = match (words.next(), words.next(), words.next()) {
                (None, None, None) => None,
                (Some("--model"), Some(model), None) => Some(model.to_string()),
                _ => return Some(Err("usage: /retry [--model MODEL]")),
            };
            Some(Ok(PlainCommand::Retry { model }))
        }
        "/limit" => {
            let max_steps = match args {
                "off" | "none" | "0" => None,
                "" => return Some(Err("usage: /limit N (steps) or /limit off")),
                n => match n.parse::<u32>() {
                    Ok(n) => Some(n),
                    Err(_) => return Some(Err("usage: /limit N (steps) or /limit off")),
                },
            };
            Some(Ok(PlainCommand::Limit { max_steps }))
        }
        "/good" | "/bad" | "/unrate" => Some(Ok(PlainCommand::Rate {
            rating: match name {
                "/good" => "good",
                "/bad" => "bad",
                _ => "",
            }
            .into(),
            comment: (!args.is_empty()).then(|| args.to_string()),
        })),
        "/queue" if args.is_empty() => Some(Ok(PlainCommand::Queue)),
        "/queue" => Some(Err("usage: /queue (lists queued messages in plain mode)")),
        _ => None,
    }
}

fn plain_command_request(command: PlainCommand, session_id: &str) -> Request {
    match command {
        PlainCommand::Retry { model } => Request::RetryRun {
            session_id: session_id.to_string(),
            expected_run_id: None,
            model,
            keep_original: true,
        },
        PlainCommand::Limit { max_steps } => Request::SetStepLimit {
            session_id: session_id.to_string(),
            max_steps,
        },
        PlainCommand::Rate { rating, comment } => Request::RateRun {
            session_id: session_id.to_string(),
            run_id: None,
            rating,
            comment,
        },
        PlainCommand::Queue => Request::GetSession {
            id: session_id.to_string(),
        },
    }
}

enum ForecastControlOutcome {
    Sent,
    Cancelled,
}

fn forecast_control_input(request: &Request) -> Option<ForecastInput> {
    match request {
        Request::RetryRun {
            session_id, model, ..
        } => Some(ForecastInput {
            session_id: Some(session_id.clone()),
            model: model.clone(),
            retry: true,
            ..Default::default()
        }),
        Request::ResumeRun { session_id } => Some(ForecastInput {
            session_id: Some(session_id.clone()),
            resume: true,
            ..Default::default()
        }),
        _ => None,
    }
}

fn forecast_control_dispatch(
    request: Request,
    confirmation_enabled: bool,
    mut send: impl FnMut(Request) -> Result<serde_json::Value>,
    mut confirm: impl FnMut(&serde_json::Value) -> Result<bool>,
) -> Result<ForecastControlOutcome> {
    let Some(input) = forecast_control_input(&request) else {
        send(request)?;
        return Ok(ForecastControlOutcome::Sent);
    };
    if !confirmation_enabled {
        send(request)?;
        return Ok(ForecastControlOutcome::Sent);
    }
    let forecast = send(Request::ForecastRun {
        input,
        for_send: true,
    })?;
    if !forecast["confirmation_required"]
        .as_bool()
        .context("forecast response did not include confirmation_required")?
    {
        send(request)?;
        return Ok(ForecastControlOutcome::Sent);
    }
    let id = forecast["confirmation_id"]
        .as_str()
        .context("forecast requires confirmation but has no consent id")?
        .to_string();
    if !confirm(&forecast)? {
        return Ok(ForecastControlOutcome::Cancelled);
    }
    send(Request::ConfirmForecast { id })?;
    send(request)?;
    Ok(ForecastControlOutcome::Sent)
}

fn forecast_confirmation_prompt(forecast: &serde_json::Value) -> String {
    let mut details = Vec::new();
    if let (Some(p50), Some(p90)) = (
        forecast["cost_usd"]["p50"].as_f64(),
        forecast["cost_usd"]["p90"].as_f64(),
    ) {
        use crate::i18n::{money, Money};
        details.push(format!(
            "estimated cost p50 {}, p90 {}",
            money(p50, Money::Estimate),
            money(p90, Money::Estimate)
        ));
    } else if forecast["unpriced"] == true {
        details.push("cost estimate unavailable".into());
    }
    if let Some(p90) = forecast["steps"]["p90"].as_f64() {
        details.push(format!("up to {p90:.0} steps at p90"));
    }
    if details.is_empty() {
        details.push("estimate unavailable".into());
    }
    format!(
        "This action requires forecast confirmation: {}. Continue? [y/N]",
        details.join("; ")
    )
}

fn ask_forecast_confirmation(
    forecast: &serde_json::Value,
    lines: &mpsc::Receiver<String>,
    say: &impl Fn(&str),
) -> Result<bool> {
    say(&forecast_confirmation_prompt(forecast));
    Ok(lines
        .recv()
        .is_ok_and(|answer| matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")))
}

fn queue_result_lines(result: &serde_json::Value) -> Result<Vec<String>> {
    let queued: Vec<QueuedMessage> = serde_json::from_value(result["queued_items"].clone())?;
    if queued.is_empty() {
        return Ok(vec!["Queue: no messages waiting.".into()]);
    }
    let mut lines = vec![format!("Queue: {}.", queued_count_text(queued.len()))];
    lines.extend(
        queued
            .iter()
            .enumerate()
            .map(|(i, item)| format!("{}. {}", i + 1, display_text(&item.content))),
    );
    Ok(lines)
}

fn empty_line_resume(session_id: &str, state: &RunState) -> Option<Request> {
    (!state.running && state.unfinished.is_some()).then(|| Request::ResumeRun {
        session_id: session_id.to_owned(),
    })
}

fn send_plain_text(
    sends: &std::cell::RefCell<crate::client::SendTracker>,
    client: &DaemonClient,
    session_id: String,
    content: String,
) {
    sends
        .borrow_mut()
        .send(client, session_id, content, SendMode::Send);
}

fn plain_rating_message(rating: &str) -> &'static str {
    match rating {
        "good" => "Rated the latest Run good; /unrate clears it.",
        "bad" => "Rated the latest Run bad; /unrate clears it.",
        _ => "Rating cleared.",
    }
}

/// A question as plain text: its number, text and numbered options.
pub(crate) fn question_text(q: &Question, n: usize, total: usize) -> String {
    let mut s = String::from("Question");
    if total > 1 {
        s.push_str(&format!(" {n} of {total}"));
    }
    s.push_str(&format!(": {}", q.question));
    for (i, o) in q.options.iter().enumerate() {
        s.push_str(&format!("\n  {}. {}", i + 1, o.label));
        if let Some(d) = &o.description {
            s.push_str(&format!(", {d}"));
        }
    }
    s.push_str(match (q.options.is_empty(), q.multi_select) {
        (true, _) => "\nType your answer.",
        (false, false) => "\nType an option number or your own answer.",
        (false, true) => "\nType option numbers separated by commas, or your own answer.",
    });
    s
}

pub fn run(paths: Paths) -> Result<()> {
    run_with_speech(paths, false)
}

pub fn run_with_speech(paths: Paths, speak: bool) -> Result<()> {
    run_inner(paths, ChatStart::Recent, "plain mode", speak)
}

// Reject unsupported built-ins before a line can reach a pending prompt,
// template or message. A double slash is an explicit literal.
fn plain_command_rejection(command: &str, reject_mcp_typos: bool) -> Option<&'static str> {
    // Input still rejects MCP-like typos, but reply unescaping needs a command boundary.
    if command
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("/mcp"))
        && (reject_mcp_typos
            || command[4..]
                .chars()
                .next()
                .is_none_or(|ch| ch == ':' || ch.is_whitespace()))
    {
        return Some(
            "MCP commands are not available in plain mode; use the full TUI, web, or CLI.",
        );
    }
    if command.starts_with("/skill:")
        || matches!(
            command.split_whitespace().next(),
            Some("/remember" | "/forget" | "/jobs")
        )
    {
        return Some("Plain mode cannot run /skill:NAME, /remember, /forget or /jobs. Use the full TUI instead.");
    }
    None
}

fn plain_switch_index(command: &str) -> Option<usize> {
    command
        .strip_prefix("/switch ")?
        .trim()
        .parse::<usize>()
        .ok()?
        .checked_sub(1)
}

fn plain_prompt_for_line<'a>(
    prompts: &'a mut VecDeque<Prompt>,
    command: &str,
) -> std::result::Result<Option<&'a mut Prompt>, &'static str> {
    // These controls neither answer nor remove a Step. Only a completed Session
    // change retires its local prompt; the daemon still owns the decision.
    if matches!(prompts.front(), Some(Prompt::Step { .. }))
        && (matches!(command, "/stop" | "/quit" | "/exit" | "/new" | "/sessions")
            || plain_switch_index(command).is_some())
    {
        return Ok(None);
    }
    if let Some(reason) = plain_command_rejection(command, true) {
        return Err(reason);
    }
    Ok(prompts.front_mut())
}

fn plain_literal_message(line: &str) -> &str {
    line.strip_prefix('/')
        .filter(|text| text.starts_with('/'))
        .unwrap_or(line)
}

fn plain_question_reply(question: &Question, text: &str) -> QuestionAnswer {
    // Only reserved commands need escaping in answers. Leave //server/share
    // and other ordinary text alone; ///jobs can still answer "//jobs".
    let mut command = text;
    while command.starts_with("//") {
        command = &command[1..];
    }
    let answer = if plain_command_rejection(command, false).is_some() {
        plain_literal_message(text)
    } else {
        text
    };
    question.parse_reply(answer)
}

const PLAIN_MCP_HELP: &str = "Plain mode recognizes but cannot run /mcp, /mcp catalog, /mcp import, /mcp log, /mcp tools, /mcp tool and /mcp:SERVER:PROMPT. Use the full TUI, web, or CLI instead.";

/// Which Session a line-mode chat opens on.
pub enum ChatStart {
    /// The most recently used one (or a new one when there are none).
    Recent,
    New,
    Session(String),
}

fn list_sessions_bounded(
    client: &DaemonClient,
    wait: &impl Fn(u64) -> Result<serde_json::Value>,
    max_rows: usize,
) -> Result<Vec<SessionInfo>> {
    if max_rows == 0 {
        return Ok(Vec::new());
    }
    let mut sessions = Vec::new();
    let mut cursor = None;
    let mut seen = HashSet::new();
    let limit = max_rows.clamp(1, 200);
    loop {
        let result = wait(client.send(Request::ListSessionsPage {
            limit: Some(limit),
            cursor: cursor.clone(),
            query: None,
            archived: None,
        }));
        let value = match result {
            Ok(value) => value,
            Err(error)
                if sessions.is_empty()
                    && cursor.is_none()
                    && crate::client::has_code(&error, codes::UNSUPPORTED, "unsupported:") =>
            {
                let legacy: Vec<SessionInfo> =
                    serde_json::from_value(wait(client.send(Request::ListSessions))?)?;
                return Ok(legacy.into_iter().take(max_rows).collect());
            }
            Err(error) => return Err(error),
        };
        let page: SessionListPage = serde_json::from_value(value)?;
        let remaining = max_rows.saturating_sub(sessions.len());
        sessions.extend(page.sessions.into_iter().take(remaining));
        let Some(next) = page.next_cursor.filter(|_| sessions.len() < max_rows) else {
            break;
        };
        if !seen.insert(next.clone()) {
            return Err(anyhow::anyhow!("daemon repeated a Session list cursor"));
        }
        cursor = Some(next);
    }
    Ok(sessions)
}

/// The line-oriented client: the TUI's `--plain`/screen-reader mode and
/// `formless chat` (SPEC §10.5).
pub fn run_with(paths: Paths, start: ChatStart, label: &str) -> Result<()> {
    run_inner(paths, start, label, false)
}

fn load_plain_config(paths: &Paths) -> Result<Config> {
    let _ = Config::persist_naming_download_migration(paths);
    let cfg = Config::load(paths)?;
    crate::i18n::set(&cfg.tui.language);
    Ok(cfg)
}

fn run_inner(paths: Paths, start: ChatStart, label: &str, mut speak: bool) -> Result<()> {
    let cfg = load_plain_config(&paths)?;
    if !cfg.provider.is_configured() {
        return Err(anyhow::anyhow!(
            formless_core::profile_setup::missing_setup_message(&paths)
        ));
    }
    formless_core::daemon::ensure_daemon(&paths)?;
    // Told in words here too: an older or rebuilt daemon, or one without
    // the approvals this client asked for (#845).
    if let Some(warning) = crate::client::check_daemon_version(&paths)? {
        println!("Warning: {warning}");
    }
    let (client, rx) = DaemonClient::connect(&paths)?;
    let sends = std::cell::RefCell::new(crate::client::SendTracker::default());
    let backlog = std::cell::RefCell::new(EventBacklog::default());
    let wait = |id: u64| wait_response(&rx, &sends, &backlog, id);
    let create = || -> Result<SessionInfo> {
        Ok(serde_json::from_value(wait(
            client.send(Request::CreateSession { name: None }),
        )?)?)
    };
    let mut session = match start {
        // Continue the most recent Session, or start one.
        ChatStart::Recent => match list_sessions_bounded(&client, &wait, 1)?.into_iter().next() {
            Some(s) => s,
            None => create()?,
        },
        ChatStart::New => create()?,
        ChatStart::Session(id) => {
            let v = wait(client.send(Request::GetSession { id: id.clone() }))
                .map_err(|e| anyhow::anyhow!("Session {id}: {e}"))?;
            serde_json::from_value(v["session"].clone())?
        }
    };
    let say = |s: &str| {
        println!("{s}");
        let _ = std::io::stdout().flush();
    };
    say(&format!(
        "Formless, {label}. Session: {}. Type a message and press Enter; /help lists commands.",
        session.name
    ));
    client.send(Request::Subscribe {
        sessions: Some(vec![session.id.clone()]),
        deltas: true,
        client: Some("TUI (plain)".into()),
        step_review_session: Some(session.id.clone()),
    });

    let mut voice = crate::voice::Voice::new(cfg.voice, &cfg.security.secret_patterns);
    if speak && !voice.configured_to_speak() {
        say("To enable --speak, set [voice].speak to a local executable and arguments in config.toml.");
        speak = false;
    }
    if speak {
        say("Speech on. Any submitted line stops speech (Esc then Enter or /speak stop).");
    }
    let (line_tx, lines) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut prompts: VecDeque<Prompt> = VecDeque::new();
    let mut reply_acks = ReplyAcks::default();
    let mut streaming = false;
    let mut feedback = PlainFeedback::default();
    let mut pulls = PullTracker::default();
    let mut template_diagnostics = VecDeque::new();
    let mut run_state = RunState::default();
    let mut snapshots = PendingSnapshots::default();
    request_session_snapshot(&client, &mut snapshots, &session.id, &run_state, false);
    let mut gap_refreshes: HashMap<u64, GapRefresh> = HashMap::new();
    loop {
        loop {
            let msg = backlog.borrow_mut().pop().or_else(|| rx.try_recv().ok());
            let Some(msg) = msg else { break };
            if let ServerMessage::Response {
                id,
                ok,
                error,
                result,
                ..
            } = &msg
            {
                sends.borrow_mut().answered(*id);
                let reply_notice = reply_acks.response(*id, *ok, result.as_ref(), error.as_deref());
                let handled_reply = reply_notice.is_some();
                if let Some(notice) = reply_notice {
                    if std::mem::take(&mut streaming) {
                        println!();
                    }
                    say(&notice);
                }
                if let (Some((sid, _, false, revision)), Some(value)) = (snapshots.get(id), result)
                {
                    if *ok && sid == &session.id {
                        for text in restore_plain_steps(
                            &mut prompts,
                            sid,
                            value,
                            *revision,
                            run_state.step_revision,
                        ) {
                            if std::mem::take(&mut streaming) {
                                println!();
                            }
                            say(&text);
                        }
                    }
                }
                for text in apply_snapshot_response(
                    &mut snapshots,
                    *id,
                    &session.id,
                    *ok,
                    result.as_ref(),
                    &mut run_state,
                ) {
                    if std::mem::take(&mut streaming) {
                        println!();
                    }
                    say(&text);
                }
                if let Some(kind) = gap_refreshes.remove(id) {
                    if *ok {
                        if streaming {
                            println!();
                            streaming = false;
                        }
                        if let Some(result) = result {
                            say(&gap_result(kind, result));
                        }
                    }
                }
                if !ok && !handled_reply {
                    say(&format!(
                        "Daemon: {}",
                        error.as_deref().unwrap_or("request failed")
                    ));
                }
            }
            let ServerMessage::Event(ev) = msg else {
                continue;
            };
            // Approvals are global; everything else is this Session's.
            let mine = ev.session_id().is_none_or(|s| s == session.id);
            if !mine && !matches!(ev, Event::ApprovalRequested { .. }) {
                continue;
            }
            if !run_state.accept(&ev) {
                continue;
            }
            if mine && voice.observe(&ev) && speak {
                if let Err(note) = voice.auto_speak(&mut speak) {
                    say(note);
                }
            }
            if let Event::ModelPullProgress {
                pull_id: Some(event_pull_id),
                done,
                ..
            } = &ev
            {
                if *done {
                    pulls.complete(event_pull_id);
                }
            }
            for (kind, request) in gap_requests(&ev) {
                if !gap_refreshes.values().any(|pending| *pending == kind) {
                    gap_refreshes.insert(client.send(request), kind);
                }
            }
            if let Event::SessionUpdated { session: updated } = &ev {
                session = updated.clone();
            }
            let text = feedback.notice(&ev, &mut streaming);
            if let Some(text) = text {
                if matches!(ev, Event::MessageDelta { .. }) || text == "\n" {
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                } else {
                    say(&text);
                }
            }
            remove_resolved_prompt(&mut prompts, &ev);
            match ev {
                Event::StepPending { step_id, .. } => {
                    queue_step(&mut prompts, &step_id, true);
                }
                Event::ApprovalRequested {
                    approval_id,
                    tool_id,
                    path_options,
                    ..
                } => prompts.push_back(Prompt::Approval {
                    id: approval_id,
                    kind: if tool_id.is_some() {
                        ApprovalKind::Tool
                    } else {
                        ApprovalKind::Other
                    },
                    path_options,
                }),
                Event::PromotionApprovalRequested { promotion_id, .. } => {
                    prompts.push_back(Prompt::Approval {
                        id: promotion_id,
                        kind: ApprovalKind::Promotion,
                        path_options: vec![],
                    })
                }
                Event::UserQuestion {
                    question_id,
                    question,
                    options,
                    mut questions,
                    ..
                } => {
                    if questions.is_empty() {
                        questions.push(Question::single(question, options));
                    }
                    say(&question_text(&questions[0], 1, questions.len()));
                    prompts.push_back(Prompt::Question {
                        id: question_id,
                        questions,
                        answers: Vec::new(),
                    });
                }
                _ => {}
            }
        }
        if let Err(note) = voice.poll() {
            voice.stop();
            say(note);
            speak = false;
        }
        let line = match lines.recv_timeout(Duration::from_millis(50)) {
            Ok(l) => l,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // A submitted line may enter a synchronous confirmation or RPC
        // wait. Stop the foreground reader before that wait, not after it.
        voice.stop();
        let text = line.trim().to_string();
        if text == "\x1b" || text == "/speak stop" {
            continue;
        }
        // A waiting prompt takes the next eligible line.
        let prompt = match plain_prompt_for_line(&mut prompts, &text) {
            Ok(prompt) => prompt,
            Err(message) => {
                say(message);
                continue;
            }
        };
        if let Some(p) = prompt {
            match p {
                Prompt::Step { id, complete } => {
                    if reply_acks.step_sent(id) {
                        say("A Step decision is still awaiting confirmation.");
                        continue;
                    }
                    if !reply_acks.has_room() {
                        say("Too many prompt replies await confirmation; wait before replying again.");
                        continue;
                    }
                    let Some((action, arguments)) = parse_step_reply(&text, *complete) else {
                        say(if *complete {
                            STEP_REPLIES
                        } else {
                            STEP_PREVIEW_REPLIES
                        });
                        continue;
                    };
                    let request = client.send(Request::StepDecision {
                        step_id: id.clone(),
                        action: action.into(),
                        arguments,
                    });
                    reply_acks.insert(
                        request,
                        PendingReply::Step {
                            id: id.clone(),
                            action,
                        },
                    );
                    // A rejected edit leaves the prompt open. Only StepResolved retires it.
                    say("Step decision sent; awaiting daemon confirmation.");
                }
                Prompt::Approval {
                    id,
                    kind,
                    path_options,
                } => {
                    let (decision, pending) =
                        match plain_approval_reply(id, *kind, path_options, &text) {
                            Ok(reply) => reply,
                            Err(error) => {
                                say(error);
                                continue;
                            }
                        };
                    if !reply_acks.has_room() {
                        say("Too many prompt replies await confirmation; wait before replying again.");
                        continue;
                    }
                    reply_acks.insert(client.send(decision), pending);
                    say("Decision sent; awaiting daemon confirmation.");
                    prompts.pop_front();
                }
                Prompt::Question {
                    id,
                    questions,
                    answers,
                } => {
                    if answers.len() + 1 == questions.len() && !reply_acks.has_room() {
                        say("Too many prompt replies await confirmation; wait before replying again.");
                        continue;
                    }
                    let answer = plain_question_reply(&questions[answers.len()], &text);
                    answers.push(answer);
                    if answers.len() < questions.len() {
                        say(&question_text(
                            &questions[answers.len()],
                            answers.len() + 1,
                            questions.len(),
                        ));
                    } else {
                        let request = client.send(Request::AnswerQuestion {
                            question_id: id.clone(),
                            answer: QuestionAnswer::summary_of(answers),
                            answers: std::mem::take(answers),
                        });
                        reply_acks.insert(request, PendingReply::Question);
                        say("Answer sent; awaiting daemon confirmation.");
                        prompts.pop_front();
                    }
                }
            }
            continue;
        }
        let templates = templates::load(&paths, &session);
        for note in crate::user_commands_ui::diagnostic_notes(&templates, &mut template_diagnostics)
        {
            if std::mem::take(&mut streaming) {
                println!();
            }
            say(&note);
        }
        match templates::expand(&templates, &text) {
            Ok(Some((source, expanded))) => {
                if source == formless_core::user_commands::Source::Project {
                    say(&format!(
                        "Project command draft:\n{}",
                        expanded
                            .split('\n')
                            .map(|line| crate::text::escape_terminal_line(
                                &escape_approval_controls(line)
                            ))
                            .collect::<Vec<_>>()
                            .join("\n")
                    ));
                    say("Send this project command? [y/N]");
                    if !lines.recv().is_ok_and(|line| {
                        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
                    }) {
                        continue;
                    }
                }
                // Do not redispatch a body beginning with slash or shell syntax.
                send_plain_text(&sends, &client, session.id.clone(), expanded);
                continue;
            }
            Err(error) => {
                say(&error);
                continue;
            }
            Ok(None) => {}
        }
        if let Some(command) = parse_plain_command(&text) {
            match command {
                Err(usage) => say(usage),
                Ok(PlainCommand::Retry { model }) => {
                    say(crate::commands::RETRY_WARNING);
                    let request = plain_command_request(PlainCommand::Retry { model }, &session.id);
                    let outcome = Config::load(&paths).and_then(|config| {
                        forecast_control_dispatch(
                            request,
                            config.limits.forecast_confirm_usd.is_some(),
                            |request| wait(client.send(request)),
                            |forecast| ask_forecast_confirmation(forecast, &lines, &say),
                        )
                    });
                    match outcome {
                        Ok(ForecastControlOutcome::Sent) => say("Retry started."),
                        Ok(ForecastControlOutcome::Cancelled) => {
                            say("Retry cancelled; no Run started.")
                        }
                        Err(error) => say(&format!("Retry: {error}")),
                    }
                }
                Ok(PlainCommand::Limit { max_steps }) => {
                    match wait(client.send(plain_command_request(
                        PlainCommand::Limit { max_steps },
                        &session.id,
                    ))) {
                        Ok(result) if result["max_steps"].is_number() => say(&format!(
                            "Step limit set to {} steps.",
                            result["max_steps"].as_u64().unwrap_or_default()
                        )),
                        Ok(_) => say("Step limit cleared."),
                        Err(error) => say(&format!("Step limit: {error}")),
                    }
                }
                Ok(PlainCommand::Rate { rating, comment }) => {
                    match wait(client.send(plain_command_request(
                        PlainCommand::Rate {
                            rating: rating.clone(),
                            comment,
                        },
                        &session.id,
                    ))) {
                        Ok(_) => say(plain_rating_message(&rating)),
                        Err(error) => say(&format!("Rating: {error}")),
                    }
                }
                Ok(PlainCommand::Queue) => {
                    match wait(client.send(plain_command_request(PlainCommand::Queue, &session.id)))
                        .and_then(|result| queue_result_lines(&result))
                    {
                        Ok(lines) => lines.iter().for_each(|line| say(line)),
                        Err(error) => say(&format!("Queue: {error}")),
                    }
                }
            }
            continue;
        }
        match text.as_str() {
            "" => {
                if let Some(request) = empty_line_resume(&session.id, &run_state) {
                    let outcome = Config::load(&paths).and_then(|config| {
                        forecast_control_dispatch(
                            request,
                            config.limits.forecast_confirm_usd.is_some(),
                            |request| wait(client.send(request)),
                            |forecast| ask_forecast_confirmation(forecast, &lines, &say),
                        )
                    });
                    match outcome {
                        Ok(ForecastControlOutcome::Sent) => {}
                        Ok(ForecastControlOutcome::Cancelled) => {
                            say("Resume cancelled; no Run started.")
                        }
                        Err(error) => say(&format!("Resume: {error}")),
                    }
                }
            }
            "/speak" => {
                if let Err(note) = voice.speak() {
                    say(note);
                }
            }
            "/quit" | "/exit" => break,
            cmd if cmd == "/pull" || cmd.starts_with("/pull ") => {
                let arguments = cmd.strip_prefix("/pull").unwrap_or_default();
                let cancelling = arguments.split_whitespace().next() == Some("cancel");
                let ticket = (!cancelling).then(|| pulls.begin());
                let features =
                    match wait_response(&rx, &sends, &backlog, client.send(Request::Ping)) {
                        Ok(result) => result,
                        Err(error) => {
                            say(&format!("Pull support check failed: {error}"));
                            continue;
                        }
                    };
                if !plain_pull_jobs_supported(&features) {
                    say("The running daemon does not support tracked Ollama pulls; restart it with this version.");
                    continue;
                }
                let request_id =
                    match dispatch_plain_pull(arguments, pulls.current_id(), |request| {
                        client.send(request)
                    }) {
                        Ok(request_id) => request_id,
                        Err(error) => {
                            say(&error);
                            continue;
                        }
                    };
                match wait_response(&rx, &sends, &backlog, request_id) {
                    Ok(result) => {
                        if let Some(started_pull_id) = result["pull_id"].as_str() {
                            if let Some(ticket) = ticket {
                                pulls.acknowledge(ticket, started_pull_id.to_string());
                            }
                        }
                        say(if cancelling {
                            "Ollama pull cancellation requested."
                        } else {
                            "Ollama pull registered; progress follows."
                        });
                    }
                    Err(error) => say(&format!("Pull: {error}")),
                }
            }
            "/security" => match wait(client.send(Request::SecurityStatus)) {
                Ok(status) => say(&formless_protocol::security_report(&status)),
                Err(error) => say(&format!("Security status: {error}")),
            },
            "/help" => {
                say("Commands: /new starts a Session, /sessions lists them, /switch N opens one, /stop stops the Run, /pull MODEL [--provider NAME] starts or attaches to a pull, /pull cancel [PULL_ID] cancels one, /files [RUN] shows tracked changes, /rewind [PATH] attempts safe restoration, /recap shows the recorded recap, /security shows grants and denials, /docs [topic] gives the guides' addresses; /docs --text [topic] reads bundled Markdown, /quit exits (Runs keep going in the daemon). Plain mode cannot run /skill:NAME, /remember, /forget or /jobs. Begin a message with // to send a literal leading slash.");
                say(PLAIN_CONTROL_HELP);
                say(PLAIN_MCP_HELP);
                say("/speak reads the latest completed answer. To stop, use Esc then Enter or /speak stop.");
                for line in crate::user_commands_ui::help_lines(&templates) {
                    say(&line);
                }
            }
            cmd if cmd == "/docs" || cmd.starts_with("/docs ") => {
                let topic = cmd["/docs".len()..].trim();
                for line in docs_lines(topic) {
                    say(&line);
                }
            }

            cmd if cmd == "/summarise-branch" || cmd.starts_with("/summarise-branch ") => {
                say("Open the full TUI or web, switch to the target Session, then use /summarise-branch SOURCE_SESSION to generate and review a candidate before inserting one note.");
            }
            cmd if cmd == "/files" || cmd.starts_with("/files ") => {
                let run_id = cmd.strip_prefix("/files").unwrap().trim();
                match wait(client.send(Request::RunFiles {
                    session_id: session.id.clone(),
                    run_id: (!run_id.is_empty()).then(|| run_id.to_string()),
                }))
                .and_then(|v| files_result_text(&v))
                {
                    Ok(text) => say(&text),
                    Err(e) => say(&format!("Files: {e}")),
                }
            }
            cmd if cmd == "/rewind" || cmd.starts_with("/rewind ") => {
                let path = cmd.strip_prefix("/rewind").unwrap().trim();
                match wait(client.send(Request::RewindRun {
                    session_id: session.id.clone(),
                    run_id: None,
                    path: (!path.is_empty()).then(|| path.to_string()),
                })) {
                    Ok(v) => say(&rewind_result_text(&v)),
                    Err(e) => say(&format!("Rewind: {e}")),
                }
            }
            "/recap" => {
                request_session_snapshot(&client, &mut snapshots, &session.id, &run_state, true);
            }
            "/stop" => {
                client.send(Request::InterruptRun {
                    session_id: session.id.clone(),
                });
            }
            "/new" => {
                let s: SessionInfo = serde_json::from_value(wait(
                    client.send(Request::CreateSession { name: None }),
                )?)?;
                voice.reset();
                switch_plain_session(
                    &client,
                    &mut session,
                    s,
                    &mut run_state,
                    &mut feedback,
                    &mut snapshots,
                    &mut prompts,
                );
                say(&format!("New Session: {}.", session.name));
            }
            "/sessions" => {
                let list = list_sessions_bounded(&client, &wait, 20)?;
                for (i, s) in list.iter().enumerate().take(20) {
                    say(&format!("{}. {}", i + 1, s.name));
                }
                say("Type /switch and a number to open one.");
            }
            cmd if cmd.starts_with("/switch ") => {
                let requested = plain_switch_index(cmd);
                let list = match requested {
                    Some(index) => list_sessions_bounded(&client, &wait, index + 1)?,
                    None => Vec::new(),
                };
                match requested.and_then(|index| list.get(index)) {
                    Some(s) => {
                        voice.reset();
                        switch_plain_session(
                            &client,
                            &mut session,
                            s.clone(),
                            &mut run_state,
                            &mut feedback,
                            &mut snapshots,
                            &mut prompts,
                        );
                        say(&format!("Switched to {}.", session.name));
                    }
                    None => say("No Session with that number; /sessions lists them."),
                }
            }
            // An unknown command is never sent to the model by mistake.
            cmd if cmd.starts_with('/') && !cmd.starts_with("//") => {
                let name = cmd.split_whitespace().next().unwrap_or(cmd);
                let suggestion =
                    crate::user_commands_ui::suggestion(&templates, name.trim_start_matches('/'))
                        .map(|text| format!(" {text}"))
                        .unwrap_or_default();
                say(&format!("{name} is not a command here; /help lists them.{suggestion} To send it as a message, begin it with //."));
            }
            msg => {
                let msg = plain_literal_message(msg);
                send_plain_text(&sends, &client, session.id.clone(), msg.to_string());
            }
        }
    }
    if run_state.running {
        say("A Run is still working in the daemon; it will continue.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_step(session: &str, id: &str, bytes: usize) -> serde_json::Value {
        serde_json::json!({
            "session_id": session, "run_id": "r", "step_id": id,
            "tool_name": "fixture-read", "arguments_preview":"{}",
            "arguments_bytes":bytes, "index":0, "count":1
        })
    }

    #[test]
    fn plain_step_attach_keeps_approvals_and_controls_separate() {
        let mut prompts = VecDeque::from([Prompt::Approval {
            id: "approval".into(),
            kind: ApprovalKind::Tool,
            path_options: vec![],
        }]);
        let value = serde_json::json!({"pending_steps":{"more":false,"prompts":[
            pending_step("elsewhere","other",2),pending_step("selected","one",2)
        ]}});
        let notices = restore_plain_steps(&mut prompts, "selected", &value, 0, 0);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("fixture-read"));
        assert!(matches!(prompts.pop_front(), Some(Prompt::Approval { .. })));
        assert!(plain_prompt_for_line(&mut prompts, "/mcp log").is_err());
        assert!(matches!(
            plain_prompt_for_line(&mut prompts, "/stop"),
            Ok(None)
        ));
        assert!(matches!(plain_prompt_for_line(&mut prompts,"continue"),
            Ok(Some(Prompt::Step { id, complete:true })) if id=="one"));
        assert_eq!(parse_step_reply("", true), Some(("continue", None)));
        assert_eq!(parse_step_reply("skip", true), Some(("skip", None)));
        assert_eq!(parse_step_reply("all", true), Some(("all", None)));
        assert_eq!(
            parse_step_reply("edit {}", true),
            Some(("edit", Some("{}".into())))
        );
        for line in ["s", "y", "always deny", "e []", "/mcp log"] {
            assert!(parse_step_reply(line, true).is_none());
        }
        let mut acks = ReplyAcks::default();
        acks.insert(
            7,
            PendingReply::Step {
                id: "one".into(),
                action: "continue",
            },
        );
        assert!(acks.step_sent("one") && !acks.step_sent("other"));
        let ack = serde_json::json!({"step_id":"one","action":"continue"});
        assert!(acks
            .response(7, true, Some(&ack), None)
            .unwrap()
            .starts_with("Step decision accepted."));
        assert!(acks.response(7, true, Some(&ack), None).is_none());
        assert!(!acks.step_sent("one"));
        assert_eq!(prompts.len(), 1);
    }

    #[test]
    fn plain_step_navigation_is_reserved_only_at_a_step() {
        let mut prompts = VecDeque::new();
        queue_step(&mut prompts, "waiting", true);
        for cmd in ["/quit", "/exit", "/new", "/sessions", "/switch 2", "/stop"] {
            assert!(matches!(plain_prompt_for_line(&mut prompts, cmd), Ok(None)));
        }
        for cmd in [
            "//quit",
            "/quit now",
            "/newer",
            "/switch",
            "/switch 0",
            "/switch x",
            "/switch 2 extra",
            "skip",
        ] {
            assert!(matches!(plain_prompt_for_line(&mut prompts, cmd),
                Ok(Some(Prompt::Step { id, .. })) if id == "waiting"));
        }
        let sessions = ["a", "b"];
        let select = |cmd| plain_switch_index(cmd).and_then(|i| sessions.get(i));
        assert_eq!(select("/switch 2"), Some(&"b"));
        assert_eq!(select("/switch 5"), None);
        assert_eq!(prompts.len(), 1);
        prompts.push_front(Prompt::Question {
            id: "q".into(),
            questions: vec![],
            answers: vec![],
        });
        for cmd in ["/quit", "/switch 2"] {
            assert!(matches!(
                plain_prompt_for_line(&mut prompts, cmd),
                Ok(Some(Prompt::Question { .. }))
            ));
        }
        prompts.push_front(Prompt::Approval {
            id: "a".into(),
            kind: ApprovalKind::Tool,
            path_options: vec![],
        });
        for cmd in ["/exit", "/new", "/sessions", "/stop"] {
            assert!(matches!(
                plain_prompt_for_line(&mut prompts, cmd),
                Ok(Some(Prompt::Approval { .. }))
            ));
        }
    }

    #[test]
    fn plain_step_navigation_restores_the_undecided_inventory_on_return() {
        let (client, sent) = DaemonClient::recording();
        let info = |id: &str| -> SessionInfo {
            serde_json::from_value(
                serde_json::json!({"id": id,"name": id,"created_at":"","updated_at":""}),
            )
            .unwrap()
        };
        let mut session = info("a");
        let mut prompts = VecDeque::new();
        queue_step(&mut prompts, "waiting", true);
        let mut snapshots = PendingSnapshots::new();
        let mut state = RunState::default();
        let mut feedback = PlainFeedback::default();
        for (target, before_restore) in [("a", 1), ("b", 0), ("a", 0)] {
            let request = switch_plain_session(
                &client,
                &mut session,
                info(target),
                &mut state,
                &mut feedback,
                &mut snapshots,
                &mut prompts,
            );
            assert_eq!(prompts.len(), before_restore);
            let subscribe: RequestEnvelope =
                serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
            let snapshot: RequestEnvelope =
                serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
            assert!(
                matches!(subscribe.request, Request::Subscribe { sessions: Some(ids), step_review_session: Some(review), .. } if ids == [target] && review == target)
            );
            assert!(matches!(snapshot.request, Request::GetSession { id } if id == target));
            assert_eq!(snapshot.id, request);
            assert!(sent.try_recv().is_err());
            let inventory = serde_json::json!({"pending_steps":{"more":false, "prompts":[pending_step("a","waiting",2)]}});
            let (sid, _, _, rev) = snapshots.remove(&request).unwrap();
            restore_plain_steps(&mut prompts, &sid, &inventory, rev, state.step_revision);
        }
        assert_eq!(prompts.len(), 1);
        assert!(
            matches!(prompts.front(), Some(Prompt::Step { id, complete: true }) if id == "waiting")
        );
    }

    #[test]
    fn plain_step_restoration_obeys_live_events_and_does_not_edit_previews() {
        let mut prompts = VecDeque::new();
        let value = serde_json::json!({"pending_steps":{"more":false,"prompts":[pending_step("s","one",8)]}});
        assert!(
            restore_plain_steps(&mut prompts, "s", &value, 0, 0)[0].contains("Incomplete preview")
        );
        for line in ["", "continue", "edit {}", "all"] {
            assert!(parse_step_reply(line, false).is_none());
        }
        assert_eq!(parse_step_reply("skip", false), Some(("skip", None)));
        let mut state = RunState::default();
        let event = Event::StepPending {
            session_id: "s".into(),
            run_id: "r".into(),
            step_id: "one".into(),
            tool_name: "read\nonly".into(),
            arguments: "{\n}".into(),
            index: 0,
            count: 1,
        };
        assert!(state.accept(&event));
        assert!(!format_event(&event, &mut false, "").unwrap().contains('\n'));
        assert!(!queue_step(&mut prompts, "one", true));
        assert!(matches!(
            prompts.front(),
            Some(Prompt::Step { complete: true, .. })
        ));
        assert!(restore_plain_steps(&mut prompts, "s", &value, 0, state.step_revision).is_empty());
        let old = state.step_revision;
        let resolved = Event::StepResolved {
            session_id: "s".into(),
            step_id: "one".into(),
            outcome: "continue".into(),
        };
        assert!(state.accept(&resolved));
        remove_resolved_prompt(&mut prompts, &resolved);
        assert!(
            restore_plain_steps(&mut prompts, "s", &value, old, state.step_revision).is_empty()
        );
        assert!(prompts.is_empty());
    }

    #[test]
    fn plain_mode_recognizes_and_rejects_mcp_slash_commands() {
        let mut prompts = VecDeque::new();
        for command in [
            "/mcp",
            "/mcp catalog",
            "/mcp import",
            "/mcp log",
            "/mcp tools",
            "/mcp:server:prompt",
            "/mcpanything",
            "/MCP log example",
            "/McP:server:prompt",
        ] {
            assert!(
                plain_prompt_for_line(&mut prompts, command).is_err(),
                "{command}"
            );
        }
        for ordinary in ["/message", "//mcp", "hello", "ไทย", "/"] {
            assert!(
                matches!(plain_prompt_for_line(&mut prompts, ordinary), Ok(None)),
                "{ordinary}"
            );
        }
        for command in [
            "/mcp",
            "/mcp catalog",
            "/mcp import",
            "/mcp log",
            "/mcp tools",
            "/mcp:SERVER:PROMPT",
        ] {
            assert!(PLAIN_MCP_HELP.contains(command), "{command}");
        }
    }

    #[test]
    fn rejected_mcp_commands_preserve_pending_approval_and_unanswered_question() {
        let mut prompts = VecDeque::from([
            Prompt::Approval {
                id: "review".into(),
                kind: ApprovalKind::Tool,
                path_options: Vec::new(),
            },
            Prompt::Question {
                id: "question".into(),
                questions: vec![Question::single("Pick".into(), vec![])],
                answers: Vec::new(),
            },
        ]);
        assert!(plain_prompt_for_line(&mut prompts, "/mcp log").is_err());
        assert_eq!(prompts.len(), 2);
        let Ok(Some(Prompt::Approval {
            id,
            kind,
            path_options,
        })) = plain_prompt_for_line(&mut prompts, "once")
        else {
            panic!("approval was consumed");
        };
        let (decision, _) = plain_approval_reply(id, *kind, path_options, "once").unwrap();
        assert!(matches!(decision, Request::ApprovalDecision {
            approval_id, approved: true, scope: ApprovalScope::Once, ..
        } if approval_id == "review"));
        prompts.pop_front();
        assert!(plain_prompt_for_line(&mut prompts, "/mcp:server:prompt").is_err());
        assert!(matches!(plain_prompt_for_line(&mut prompts, "my answer"),
            Ok(Some(Prompt::Question { id, answers, .. })) if id == "question" && answers.is_empty()));
    }

    fn retrying_event() -> Event {
        serde_json::from_value(serde_json::json!({
            "type": "provider_retrying",
            "session_id": "s",
            "run_id": "r",
            "reason": "rate limited",
            "wait_secs": 8,
            "attempt": 2,
            "max_attempts": 5,
            "model": "fixture",
            "retry_at_ms": 0
        }))
        .unwrap()
    }

    #[test]
    fn plain_job_skill_and_memory_commands_leave_pending_prompts_untouched() {
        let mut prompts = VecDeque::new();
        let commands = [
            "/jobs",
            "/jobs run example",
            "/jobs\trun example",
            "/skill:example args",
            "/remember example",
            "/forget example",
        ];
        for command in commands {
            assert!(plain_prompt_for_line(&mut prompts, command).is_err());
        }
        prompts.push_back(Prompt::Approval {
            id: "review".into(),
            kind: ApprovalKind::Tool,
            path_options: Vec::new(),
        });
        prompts.push_back(Prompt::Question {
            id: "question".into(),
            questions: vec![Question::single("Pick".into(), vec![])],
            answers: Vec::new(),
        });
        for command in commands {
            assert!(plain_prompt_for_line(&mut prompts, command).is_err());
        }
        assert!(matches!(plain_prompt_for_line(&mut prompts, "once"),
            Ok(Some(Prompt::Approval { id, .. })) if id == "review"));
        prompts.pop_front();
        for command in commands {
            assert!(plain_prompt_for_line(&mut prompts, command).is_err());
        }
        for answer in [
            "my answer",
            "/jobsworth",
            "/remembered",
            "/forgetful",
            "/skillset",
            "//jobs run example",
        ] {
            assert!(matches!(plain_prompt_for_line(&mut prompts, answer),
                Ok(Some(Prompt::Question { id, answers, .. })) if id == "question" && answers.is_empty()));
        }
    }

    #[test]
    fn plain_escaped_commands_remain_literal_messages() {
        let mut prompts = VecDeque::new();
        for (input, expected) in [
            ("//jobs run example", "/jobs run example"),
            ("//skill:example", "/skill:example"),
            ("//remember example", "/remember example"),
            ("//forget example", "/forget example"),
            ("//mcp log", "/mcp log"),
            ("ordinary text", "ordinary text"),
        ] {
            assert!(matches!(
                plain_prompt_for_line(&mut prompts, input),
                Ok(None)
            ));
            assert_eq!(plain_literal_message(input), expected);
        }
    }

    #[test]
    fn plain_question_escapes_only_reserved_commands() {
        let mut question = Question::single("Pick".into(), vec!["first".into(), "second".into()]);
        for (input, expected) in [
            ("//jobs", "/jobs"),
            ("//jobs run example", "/jobs run example"),
            ("///jobs", "//jobs"),
            ("//skill:example", "/skill:example"),
            ("//remember example", "/remember example"),
            ("//forget example", "/forget example"),
            ("//mcp log", "/mcp log"),
            ("//McP:server:prompt", "/McP:server:prompt"),
            ("//server/share", "//server/share"),
            ("//mcp-server/share", "//mcp-server/share"),
            ("//MCP/share", "//MCP/share"),
            ("//mcpanything", "//mcpanything"),
            ("//jobs/data", "//jobs/data"),
            ("//jobsworth", "//jobsworth"),
            ("my answer", "my answer"),
        ] {
            let answer = plain_question_reply(&question, input);
            assert!(answer.selected.is_empty());
            assert_eq!(answer.text.as_deref(), Some(expected));
            assert_eq!(QuestionAnswer::summary_of(&[answer]), expected);
        }
        assert_eq!(
            plain_question_reply(&question, "2"),
            question.parse_reply("2")
        );
        question.multi_select = true;
        assert_eq!(
            plain_question_reply(&question, "1,2"),
            question.parse_reply("1,2")
        );
        assert!(plain_approval_reply("review", ApprovalKind::Tool, &[], "//jobs").is_err());
    }

    #[test]
    fn retry_and_queue_events_are_announced_as_plain_sentences() {
        let retry = retrying_event();
        let expected = "Rate limited. Retrying in 8 seconds, attempt 2 of 5. /stop gives up.";
        let headless_expected =
            "Rate limited. Retrying in 8 seconds, attempt 2 of 5. Ctrl-C interrupts.";
        assert_eq!(
            format_event(&retry, &mut false, "").as_deref(),
            Some(expected)
        );
        assert_eq!(
            LiveFeedback::default().event(&retry).as_deref(),
            Some(headless_expected)
        );

        let mut streaming = true;
        assert_eq!(
            format_event(&retry, &mut streaming, "").as_deref(),
            Some("\nRate limited. Retrying in 8 seconds, attempt 2 of 5. /stop gives up.")
        );
        assert!(!streaming);

        let queue = Event::QueueChanged {
            session_id: "s".into(),
            queued: vec![QueuedMessage {
                id: 1,
                content: "queued".into(),
                revision: Some(1),
            }],
        };
        assert_eq!(
            format_event(&queue, &mut false, "").as_deref(),
            Some("Queue changed: 1 message waiting.")
        );
    }

    #[test]
    fn plain_retry_limit_rating_and_queue_commands_are_reserved() {
        for (input, expected) in [
            ("/retry", PlainCommand::Retry { model: None }),
            (
                "/retry --model fixture/model",
                PlainCommand::Retry {
                    model: Some("fixture/model".into()),
                },
            ),
            ("/limit 4", PlainCommand::Limit { max_steps: Some(4) }),
            ("/limit off", PlainCommand::Limit { max_steps: None }),
            (
                "/good helpful",
                PlainCommand::Rate {
                    rating: "good".into(),
                    comment: Some("helpful".into()),
                },
            ),
            (
                "/bad",
                PlainCommand::Rate {
                    rating: "bad".into(),
                    comment: None,
                },
            ),
            (
                "/unrate",
                PlainCommand::Rate {
                    rating: "".into(),
                    comment: None,
                },
            ),
            ("/queue", PlainCommand::Queue),
        ] {
            assert_eq!(parse_plain_command(input), Some(Ok(expected)), "{input}");
        }
        assert!(matches!(parse_plain_command("/retry other"), Some(Err(_))));
        assert!(matches!(parse_plain_command("/queue rm 1"), Some(Err(_))));
        assert!(parse_plain_command("/retryx").is_none());
        assert!(parse_plain_command("//retry").is_none());
        assert!(PLAIN_CONTROL_HELP.contains("does not undo Tool effects"));
        for command in ["/retry", "/limit", "/good", "/bad", "/unrate", "/queue"] {
            assert!(PLAIN_CONTROL_HELP.contains(command), "{command}");
        }
    }

    #[test]
    fn plain_command_dispatch_builds_daemon_requests() {
        let dispatch = |input| {
            plain_command_request(parse_plain_command(input).unwrap().unwrap(), "session-a")
        };
        assert!(matches!(
            dispatch("/retry --model fixture/model"),
            Request::RetryRun { session_id, expected_run_id: None, model: Some(model), keep_original: true }
                if session_id == "session-a" && model == "fixture/model"
        ));
        assert!(matches!(
            dispatch("/limit off"),
            Request::SetStepLimit { session_id, max_steps: None }
                if session_id == "session-a"
        ));
        assert!(matches!(
            dispatch("/good clear prose"),
            Request::RateRun { session_id, run_id: None, rating, comment: Some(comment) }
                if session_id == "session-a" && rating == "good" && comment == "clear prose"
        ));
        assert!(matches!(
            dispatch("/bad"),
            Request::RateRun { rating, comment: None, .. } if rating == "bad"
        ));
        assert!(matches!(
            dispatch("/unrate"),
            Request::RateRun { rating, comment: None, .. } if rating.is_empty()
        ));
        assert!(matches!(
            dispatch("/queue"),
            Request::GetSession { id } if id == "session-a"
        ));

        let (client, sent) = crate::client::DaemonClient::recording();
        client.send(dispatch("/retry"));
        let envelope: formless_protocol::RequestEnvelope =
            serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert!(matches!(envelope.request, Request::RetryRun { .. }));
    }

    #[test]
    fn plain_startup_uses_configured_locale_for_forecasts() {
        let app = crate::tests::test_app();
        let mut cfg = Config::default();
        let forecast = serde_json::json!({"cost_usd": {"p50": 0.00005, "p90": 1234.5}});
        crate::i18n::with_lang(crate::i18n::Lang::En, || {
            for (language, expected) in [
                ("th", "p50 US$0.0001, p90 US$1,234.5000"),
                ("en", "p50 $0.0001, p90 $1,234.5000"),
            ] {
                cfg.tui.language = language.into();
                cfg.save(&app.paths).unwrap();
                load_plain_config(&app.paths).unwrap();
                let prompt = forecast_confirmation_prompt(&forecast);
                assert!(prompt.contains(expected), "{language}: {prompt}");
            }
        });
    }

    #[test]
    fn plain_forecast_uses_the_shared_estimate_precision() {
        crate::i18n::with_system_locale("de-DE", || {
            let prompt = forecast_confirmation_prompt(&serde_json::json!({
                "cost_usd": {"p50": 0.00005, "p90": 1234.5}
            }));
            assert!(
                prompt.contains("p50 0,0001\u{a0}$, p90 1.234,5000\u{a0}$"),
                "{prompt}"
            );
        });
    }

    #[test]
    fn plain_retry_and_resume_confirm_forecasts_before_dispatch() {
        for (request, retry) in [
            (
                Request::RetryRun {
                    session_id: "s".into(),
                    expected_run_id: None,
                    model: Some("fixture".into()),
                    keep_original: true,
                },
                true,
            ),
            (
                Request::ResumeRun {
                    session_id: "s".into(),
                },
                false,
            ),
        ] {
            let calls = std::cell::RefCell::new(Vec::new());
            let outcome = forecast_control_dispatch(
                request,
                true,
                |request| match request {
                    Request::ForecastRun { input, for_send } => {
                        assert!(for_send);
                        assert_eq!(input.session_id.as_deref(), Some("s"));
                        assert_eq!(input.retry, retry);
                        assert_eq!(input.resume, !retry);
                        if retry {
                            assert_eq!(input.model.as_deref(), Some("fixture"));
                        }
                        calls.borrow_mut().push("preview");
                        Ok(serde_json::json!({
                            "confirmation_required": true,
                            "confirmation_id": "consent",
                            "cost_usd": {"p50": 0.01, "p90": 0.02},
                            "steps": {"p50": 1.0, "p90": 3.0},
                            "unpriced": false
                        }))
                    }
                    Request::ConfirmForecast { id } => {
                        assert_eq!(id, "consent");
                        calls.borrow_mut().push("confirm");
                        Ok(serde_json::json!({"confirmed": true}))
                    }
                    Request::RetryRun { .. } => {
                        calls.borrow_mut().push("retry");
                        Ok(serde_json::json!({"started": true}))
                    }
                    Request::ResumeRun { .. } => {
                        calls.borrow_mut().push("resume");
                        Ok(serde_json::json!({"started": true}))
                    }
                    _ => panic!("unexpected request"),
                },
                |forecast| {
                    assert!(forecast_confirmation_prompt(forecast).contains("p90 $0.0200"));
                    Ok(true)
                },
            )
            .unwrap();
            assert!(matches!(outcome, ForecastControlOutcome::Sent));
            assert_eq!(
                *calls.borrow(),
                if retry {
                    ["preview", "confirm", "retry"]
                } else {
                    ["preview", "confirm", "resume"]
                }
            );
        }
    }

    #[test]
    fn declining_plain_forecast_does_not_dispatch_retry_or_resume() {
        let calls = std::cell::RefCell::new(Vec::new());
        let outcome = forecast_control_dispatch(
            Request::ResumeRun {
                session_id: "s".into(),
            },
            true,
            |request| match request {
                Request::ForecastRun { .. } => {
                    calls.borrow_mut().push("preview");
                    Ok(serde_json::json!({
                        "confirmation_required": true,
                        "confirmation_id": "consent"
                    }))
                }
                _ => panic!("declined forecast must not dispatch control"),
            },
            |_| Ok(false),
        )
        .unwrap();
        assert!(matches!(outcome, ForecastControlOutcome::Cancelled));
        assert_eq!(*calls.borrow(), ["preview"]);
    }

    #[tokio::test]
    async fn simulated_provider_retry_reaches_plain_and_headless_announcements() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_request(stream: &mut tokio::net::TcpStream) {
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                assert_ne!(n, 0, "provider closed before sending its request");
                bytes.extend_from_slice(&chunk[..n]);
                let Some(headers_end) = bytes
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|position| position + 4)
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&bytes[..headers_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or_default();
                if bytes.len() >= headers_end + content_length {
                    return;
                }
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                read_request(&mut stream).await;
                let (status, content_type, retry_after, body) = if attempt == 0 {
                    (
                        "429 Too Many Requests",
                        "application/json",
                        "Retry-After: 0\r\n",
                        r#"{"error":{"message":"rate limited"}}"#,
                    )
                } else {
                    (
                        "200 OK",
                        "text/event-stream",
                        "",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{retry_after}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let config = formless_core::config::ProviderCfg {
            base_url: "http://simulated-provider.invalid/v1".into(),
            api_style: "chat".into(),
            model: "fixture-model".into(),
            proxy,
            max_retries: 1,
            max_backoff_secs: 0,
            fallback_models: Vec::new(),
            ..Default::default()
        };
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hook_capture = captured.clone();
        let provider = formless_core::provider::Provider::new(config, "fixture-key".into())
            .unwrap()
            .with_retry_hook(std::sync::Arc::new(move |notice| {
                let event: Event = serde_json::from_value(serde_json::json!({
                    "type":"provider_retrying",
                    "session_id":"session-a",
                    "run_id":"run-a",
                    "reason":notice.reason,
                    "wait_secs":notice.wait.as_secs_f64().ceil() as u64,
                    "attempt":notice.attempt,
                    "max_attempts":notice.max_attempts,
                    "model":"fixture-model",
                    "retry_at_ms":0
                }))
                .unwrap();
                let mut streaming = false;
                let plain = format_event(&event, &mut streaming, "").unwrap();
                let mut feedback = LiveFeedback::default();
                let headless = feedback.event(&event).unwrap();
                hook_capture.lock().unwrap().push((plain, headless));
            }));
        let answer = provider
            .chat_stream(
                &[],
                &[],
                "fixture-model",
                None,
                &tokio_util::sync::CancellationToken::new(),
                |_, _| {},
            )
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(answer.content, "ok");
        let (plain, headless) = captured.lock().unwrap().pop().unwrap();
        assert!(plain.starts_with("Rate limited. Retrying in "), "{plain}");
        assert!(plain.ends_with("/stop gives up."), "{plain}");
        assert!(
            headless.starts_with("Rate limited. Retrying in "),
            "{headless}"
        );
        assert!(headless.ends_with("Ctrl-C interrupts."), "{headless}");
        assert!(!headless.contains("/stop"), "{headless}");
    }

    #[test]
    fn queue_command_lists_sanitized_message_text() {
        let lines = queue_result_lines(&serde_json::json!({
            "queued_items": [{"id": 1, "content": "line\n\u{001b}[31mred", "revision": 1}]
        }))
        .unwrap();
        assert_eq!(lines[0], "Queue: 1 message waiting.");
        assert_eq!(lines[1], "1. line\\n\\u{1b}[31mred");
        assert_eq!(
            queue_result_lines(&serde_json::json!({"queued_items": []})).unwrap(),
            ["Queue: no messages waiting."]
        );
    }

    #[test]
    fn empty_enter_resumes_only_an_unfinished_idle_run() {
        let mut state = RunState {
            unfinished: Some(UnfinishedRun {
                run_id: "r".into(),
                status: "paused".into(),
                error: String::new(),
            }),
            ..RunState::default()
        };
        assert!(matches!(
            empty_line_resume("s", &state),
            Some(Request::ResumeRun { session_id }) if session_id == "s"
        ));
        state.running = true;
        assert!(empty_line_resume("s", &state).is_none());
        state.running = false;
        state.unfinished = None;
        assert!(empty_line_resume("s", &state).is_none());
    }

    #[test]
    fn interrupted_run_finished_event_enables_empty_enter_resume() {
        let mut state = RunState::default();
        assert!(state.accept(&Event::RunStarted {
            session_id: "s".into(),
            run_id: "r".into(),
        }));
        assert!(state.running);
        assert!(state.accept(&Event::RunFinished {
            session_id: "s".into(),
            run_id: "r".into(),
            status: "interrupted".into(),
        }));
        assert!(!state.running);
        assert_eq!(
            state.unfinished.as_ref().map(|run| run.status.as_str()),
            Some("interrupted")
        );
        assert!(matches!(
            empty_line_resume("s", &state),
            Some(Request::ResumeRun { session_id }) if session_id == "s"
        ));
    }

    #[test]
    fn switching_to_paused_session_applies_its_snapshot_before_empty_enter() {
        let (client, sent) = crate::client::DaemonClient::recording();
        let mut session: SessionInfo = serde_json::from_value(serde_json::json!({
            "id": "active",
            "name": "active",
            "created_at": "",
            "updated_at": ""
        }))
        .unwrap();
        let mut state = RunState::default();
        assert!(state.accept(&Event::RunStarted {
            session_id: "active".into(),
            run_id: "active-run".into(),
        }));
        assert!(state.running);
        let mut feedback = PlainFeedback::default();
        let mut snapshots = PendingSnapshots::default();
        let active_snapshot_id =
            request_session_snapshot(&client, &mut snapshots, &session.id, &state, false);
        let paused_snapshot_id = switch_plain_session(
            &client,
            &mut session,
            serde_json::from_value(serde_json::json!({
                "id": "paused",
                "name": "paused",
                "created_at": "",
                "updated_at": ""
            }))
            .unwrap(),
            &mut state,
            &mut feedback,
            &mut snapshots,
            &mut VecDeque::new(),
        );
        assert_eq!(session.id, "paused");
        assert!(!state.running);

        let requests: Vec<RequestEnvelope> = sent
            .try_iter()
            .map(|line| serde_json::from_str(&line).unwrap())
            .collect();
        assert_eq!(requests.len(), 3);
        assert!(matches!(
            &requests[0].request,
            Request::GetSession { id } if id == "active"
        ));
        assert!(matches!(
            &requests[1].request,
            Request::Subscribe { sessions: Some(sessions), deltas: true, client: Some(client), step_review_session: Some(review) }
                if sessions == &["paused"] && review == "paused" && client == "TUI (plain)"
        ));
        assert!(matches!(
            &requests[2].request,
            Request::GetSession { id } if id == "paused"
        ));

        let stale_active_snapshot = serde_json::json!({
            "running": true,
            "latest_run": {"run_id": "active-run", "status": "running"},
            "unfinished_run": null,
            "plan": []
        });
        assert!(apply_snapshot_response(
            &mut snapshots,
            active_snapshot_id,
            &session.id,
            true,
            Some(&stale_active_snapshot),
            &mut state,
        )
        .is_empty());
        assert!(!state.running);

        let paused_snapshot = serde_json::json!({
            "running": false,
            "latest_run": {"run_id": "paused-run", "status": "paused"},
            "unfinished_run": {
                "run_id": "paused-run",
                "status": "paused",
                "error": "paused for review"
            },
            "plan": []
        });
        apply_snapshot_response(
            &mut snapshots,
            paused_snapshot_id,
            &session.id,
            true,
            Some(&paused_snapshot),
            &mut state,
        );
        assert!(!state.running);
        assert!(state.unfinished.is_some());
        assert!(matches!(
            empty_line_resume(&session.id, &state),
            Some(Request::ResumeRun { session_id }) if session_id == "paused"
        ));
    }

    #[test]
    fn switching_to_running_session_never_enables_empty_enter_resume() {
        let (client, _sent) = crate::client::DaemonClient::recording();
        let mut session: SessionInfo = serde_json::from_value(serde_json::json!({
            "id": "active",
            "name": "active",
            "created_at": "",
            "updated_at": ""
        }))
        .unwrap();
        let mut state = RunState::default();
        assert!(state.accept(&Event::RunStarted {
            session_id: "active".into(),
            run_id: "active-run".into(),
        }));
        let mut feedback = PlainFeedback::default();
        let mut snapshots = PendingSnapshots::default();
        switch_plain_session(
            &client,
            &mut session,
            serde_json::from_value(serde_json::json!({
                "id": "running",
                "name": "running",
                "created_at": "",
                "updated_at": ""
            }))
            .unwrap(),
            &mut state,
            &mut feedback,
            &mut snapshots,
            &mut VecDeque::new(),
        );
        let running_snapshot = serde_json::json!({
            "running": true,
            "latest_run": {"run_id": "running-run", "status": "running"},
            "unfinished_run": {
                "run_id": "running-run",
                "status": "paused",
                "error": "stale stored metadata"
            },
            "plan": []
        });
        let request_id = *snapshots.keys().next().unwrap();
        apply_snapshot_response(
            &mut snapshots,
            request_id,
            &session.id,
            true,
            Some(&running_snapshot),
            &mut state,
        );
        assert!(state.running);
        assert!(state.unfinished.is_none());
        assert!(empty_line_resume(&session.id, &state).is_none());
    }

    #[test]
    fn active_plain_followups_use_send_mode_for_harness_queueing() {
        let mut state = RunState::default();
        let generation = state.generation;
        let snapshot = serde_json::json!({
            "running": true,
            "latest_run": {"run_id": "active-run", "status": "running"},
            "unfinished_run": null,
            "plan": [],
            "plan_state": null,
            "last_recap": null
        });
        assert!(state.snapshot(generation, &snapshot, false).is_empty());
        assert!(state.running);

        let (client, sent) = crate::client::DaemonClient::recording();
        let sends = std::cell::RefCell::new(crate::client::SendTracker::default());
        send_plain_text(&sends, &client, "s".into(), "follow-up".into());
        let request: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert!(matches!(
            request.request,
            Request::SendMessage {
                session_id,
                content,
                mode: SendMode::Send,
                ..
            } if session_id == "s" && content == "follow-up"
        ));
    }

    #[test]
    fn plain_rating_messages_describe_runs_without_emoji() {
        assert_eq!(
            plain_rating_message("good"),
            "Rated the latest Run good; /unrate clears it."
        );
        assert_eq!(
            plain_rating_message("bad"),
            "Rated the latest Run bad; /unrate clears it."
        );
        assert_eq!(plain_rating_message(""), "Rating cleared.");
    }

    fn progress(id: Option<&str>, fraction: f64) -> Event {
        Event::ToolProgress {
            invocation_id: id.map(str::to_owned),
            session_id: "s".into(),
            run_id: "r".into(),
            tool_name: "same".into(),
            depth: 0,
            fraction: Some(fraction),
            label: "line\n\u{1b}[31m\u{202e}".into(),
        }
    }

    #[test]
    fn progress_throttles_exact_ids_and_keeps_background_identity() {
        let mut feedback = LiveFeedback::default();
        let first = feedback.event(&progress(Some("one"), 0.01)).unwrap();
        assert!(first.contains("[one]"));
        assert!(!first.contains('\u{1b}'));
        assert!(!first.contains('\u{202e}'));
        assert!(feedback.event(&progress(Some("one"), 0.02)).is_none());
        assert!(feedback.event(&progress(Some("two"), 0.02)).is_some());
        assert!(feedback.event(&progress(Some("one"), 0.25)).is_some());
        assert!(feedback.event(&progress(Some("one"), 1.0)).is_some());
        assert!(feedback.event(&progress(Some("one"), 1.0)).is_none());
        assert!(feedback.event(&progress(None, 1.0)).is_none());
        feedback.event(&Event::RunFinished {
            session_id: "s".into(),
            run_id: "r".into(),
            status: "completed".into(),
        });
        assert!(feedback.progress.keys().any(|(_, id)| id == "two"));
        feedback.event(&Event::InvocationCompleted {
            session_id: "s".into(),
            invocation_id: Some("two".into()),
            handle: "h".into(),
            tool_name: "same".into(),
            ok: true,
        });
        assert!(!feedback.progress.keys().any(|(_, id)| id == "two"));
    }

    #[test]
    fn plain_tool_labels_appear_only_for_overlapping_calls_and_stay_stable() {
        let start = |id: &str| Event::ToolCallStarted {
            invocation_id: Some(id.into()),
            session_id: "s".into(),
            run_id: "r".into(),
            tool_name: "same".into(),
            version: 1,
            arguments: "{}".into(),
            depth: 0,
        };
        let finish = |id: &str| Event::ToolCallFinished {
            invocation_id: Some(id.into()),
            session_id: "s".into(),
            run_id: "r".into(),
            tool_name: "same".into(),
            ok: true,
            elapsed_ms: 1,
        };
        let first = "a00a00a0-1000-4000-8000-000000000001";
        let second = "a00a00a0-1000-4000-8000-000000000002";
        let mut streaming = false;
        let mut sequential = PlainFeedback::default();
        for id in [first, second] {
            assert_eq!(
                sequential.notice(&start(id), &mut streaming).as_deref(),
                Some("Tool started: same.")
            );
            assert_eq!(
                sequential.notice(&finish(id), &mut streaming).as_deref(),
                Some("Tool finished: same.")
            );
        }

        let mut parallel = PlainFeedback::default();
        assert_eq!(
            parallel.notice(&start(first), &mut streaming).as_deref(),
            Some("Tool started: same.")
        );
        assert_eq!(
            parallel.notice(&start(second), &mut streaming).as_deref(),
            Some("Tool started: same #2.")
        );
        let status = parallel
            .notice(&progress(Some(first), 0.5), &mut streaming)
            .unwrap();
        assert!(
            status.starts_with("Tool progress: same #1: 50%"),
            "{status}"
        );
        assert!(!status.contains(first));
        let pending = Event::InvocationPending {
            invocation_id: Some(first.into()),
            session_id: "s".into(),
            run_id: "r".into(),
            tool_name: "same".into(),
            handle: "cancel-handle".into(),
        };
        assert_eq!(
            parallel.notice(&pending, &mut streaming).as_deref(),
            Some("Tool same #1 continues in the background (cancel-handle).")
        );
        assert_eq!(
            parallel.notice(&finish(second), &mut streaming).as_deref(),
            Some("Tool finished: same #2.")
        );
        parallel.notice(
            &Event::RunFinished {
                session_id: "s".into(),
                run_id: "r".into(),
                status: "completed".into(),
            },
            &mut streaming,
        );
        let completed = Event::InvocationCompleted {
            invocation_id: Some(first.into()),
            session_id: "s".into(),
            tool_name: "same".into(),
            handle: "cancel-handle".into(),
            ok: true,
        };
        assert_eq!(
            parallel.notice(&completed, &mut streaming).as_deref(),
            Some("Background Tool same #1 finished.")
        );
        assert!(parallel.calls.is_empty());
    }

    #[test]
    fn rpc_wait_preserves_interleaved_critical_events_and_responses_in_order() {
        let (tx, rx) = mpsc::channel();
        tx.send(ServerMessage::Event(Event::RunStarted {
            session_id: "s".into(),
            run_id: "r".into(),
        }))
        .unwrap();
        tx.send(ServerMessage::Response {
            id: 8,
            ok: false,
            result: None,
            error: Some("other request".into()),
        })
        .unwrap();
        tx.send(ServerMessage::Event(Event::PlanUpdated {
            session_id: "s".into(),
            items: vec![],
            plan_state: None,
        }))
        .unwrap();
        tx.send(ServerMessage::Response {
            id: 9,
            ok: true,
            result: Some(serde_json::json!({"files": []})),
            error: None,
        })
        .unwrap();
        let backlog = std::cell::RefCell::new(EventBacklog::default());
        let sends = std::cell::RefCell::new(crate::client::SendTracker::default());
        assert_eq!(
            wait_response(&rx, &sends, &backlog, 9).unwrap()["files"],
            serde_json::json!([])
        );
        let mut backlog = backlog.borrow_mut();
        assert!(matches!(
            backlog.pop(),
            Some(ServerMessage::Event(Event::RunStarted { .. }))
        ));
        assert!(matches!(
            backlog.pop(),
            Some(ServerMessage::Response { id: 8, .. })
        ));
        assert!(matches!(
            backlog.pop(),
            Some(ServerMessage::Event(Event::PlanUpdated { .. }))
        ));
        assert!(backlog.pop().is_none());
        assert_eq!(backlog.bytes, 0);
        backlog.bytes = 4 * 1024 * 1024;
        assert!(backlog
            .push(ServerMessage::Event(Event::Note {
                session_id: None,
                text: "overflow".into()
            }))
            .unwrap_err()
            .to_string()
            .contains("reconnect"));
    }

    #[test]
    fn unfinished_calls_are_not_reported_as_finished() {
        let text = recap_text(&RunRecap {
            total_calls: Some(5),
            unfinished_calls: 5,
            ..Default::default()
        });
        assert!(
            text.contains("5 total calls; 0 finished calls; 5 unfinished calls"),
            "{text}"
        );
        assert!(text.contains("Used: none recorded"));
        let legacy = recap_text(&RunRecap::default());
        assert!(legacy.contains("unknown total calls; unknown finished calls"));
    }

    #[test]
    fn snapshot_restores_once_and_live_new_run_rejects_old_recap() {
        let recap = RunRecap {
            status: "paused".into(),
            total_calls: Some(5),
            unfinished_calls: 1,
            used: vec!["read ×4".into()],
            built: vec!["created helper v1".into()],
            files: vec!["modified a.rs".into()],
            steered: 2,
            untracked_writes_possible: true,
            ..Default::default()
        };
        let snapshot = serde_json::json!({"latest_run": {"run_id":"old"}, "last_recap": RecordedRunRecap { run_id: "old".into(), recap: recap.clone() }, "plan": [{"content":"finish","status":"in_progress"}], "plan_state": {"run_id":"old","run_status":"paused","origin":"live"}});
        let mut state = RunState::default();
        let lines = state.snapshot(0, &snapshot, false);
        assert_eq!(lines.len(), 2);
        for required in [
            "status paused",
            "5 total calls",
            "1 unfinished",
            "2 steering",
            "Used: read",
            "Built: created helper",
            "Files: modified",
            "Untracked writes",
        ] {
            assert!(lines[1].contains(required), "{}", lines[1]);
        }
        assert!(lines[0].contains("0/1 done; paused; live. Current: finish."));
        assert!(state.snapshot(0, &snapshot, false).is_empty());
        assert!(!state.accept(&Event::RunRecap {
            session_id: "s".into(),
            run_id: "old".into(),
            recap: recap.clone()
        }));
        assert!(state.accept(&Event::RunStarted {
            session_id: "s".into(),
            run_id: "new".into()
        }));
        assert!(state.snapshot(0, &snapshot, false).is_empty());
        assert!(!state.accept(&Event::RunRecap {
            session_id: "s".into(),
            run_id: "old".into(),
            recap
        }));
        assert!(state.recap.is_none());
    }

    #[test]
    fn gap_recovery_requests_and_prints_recorded_usage_and_activity() {
        let ev = Event::DeltasDropped {
            session_id: "s".into(),
            run_id: "r".into(),
            kinds: vec![
                DroppedEventKind::RunUsage,
                DroppedEventKind::InvocationActivity,
                DroppedEventKind::ToolProgress,
            ],
            handle: None,
            model: None,
        };
        let requests = gap_requests(&ev);
        assert_eq!(requests.len(), 2);
        assert!(
            matches!(&requests[0].1, Request::SessionUsage { session_id } if session_id == "s")
        );
        assert!(matches!(requests[1].1, Request::ListInvocations));
        let text = gap_result(
            GapRefresh::Usage,
            &serde_json::json!({"last_run": UsageInfo { steps: 3, ..UsageInfo::default() }}),
        );
        assert!(text.contains("Recorded usage: 3 steps"));
        assert_eq!(
            gap_result(GapRefresh::Invocations, &serde_json::json!([])),
            "Recorded tools: 0 running, 0 stalled."
        );
    }

    #[test]
    fn plain_scope_help_uses_a_reply_available_for_every_path() {
        let option = |cap: &str, wider: &str| PathOption {
            capability: cap.to_owned(),
            choices: vec![
                PathChoice {
                    kind: "folder".into(),
                    path: "/demo/sub".into(),
                    ..Default::default()
                },
                PathChoice {
                    kind: wider.into(),
                    path: "/demo".into(),
                    ..Default::default()
                },
            ],
        };
        assert!(plain_scope_hint(&[]).is_none());
        for wider in ["repo", "project"] {
            let choices = [option("fs:read:/demo/sub", wider)];
            let hint = plain_scope_hint(&choices).unwrap();
            assert!(hint.contains(&format!("y {wider}")));
            assert!(!hint.contains("y folder"));
            assert!(plain_approval_reply(
                "id",
                ApprovalKind::Tool,
                &choices,
                &format!("y {wider}")
            )
            .is_ok());
        }
        let different = [
            option("fs:read:/demo/sub", "repo"),
            option("fs:write:/demo/sub", "project"),
        ];
        let hint = plain_scope_hint(&different).unwrap();
        assert!(hint.contains("Reply without a scope"));
        assert!(plain_approval_reply("id", ApprovalKind::Tool, &different, "y repo").is_err());
    }

    #[test]
    fn plain_approval_uses_only_scopes_offered_by_the_daemon() {
        let option = PathOption {
            capability: "fs:read:/fixture/a".into(),
            choices: vec![
                PathChoice {
                    path: "/fixture/a".into(),
                    kind: "file".into(),
                    ..Default::default()
                },
                PathChoice {
                    path: "/fixture".into(),
                    kind: "folder".into(),
                    ..Default::default()
                },
            ],
        };
        let options = [option];
        let (
            Request::ApprovalDecision {
                approved: true,
                scope: ApprovalScope::Always,
                paths,
                remember_denial: false,
                ..
            },
            _,
        ) = plain_approval_reply("id", ApprovalKind::Tool, &options, "y folder").unwrap()
        else {
            panic!("expected approval")
        };
        assert_eq!(
            paths.get("fs:read:/fixture/a").map(String::as_str),
            Some("/fixture")
        );
        for invalid in [
            "y repo",
            "o folder",
            "n folder",
            "y /arbitrary",
            "always deny folder",
        ] {
            assert!(plain_approval_reply("id", ApprovalKind::Tool, &options, invalid).is_err());
        }
        for (answer, remember) in [("n", false), ("N", false), ("always deny", true)] {
            assert!(
                matches!(plain_approval_reply("id",ApprovalKind::Tool,&options,answer), Ok((Request::ApprovalDecision {approved:false,remember_denial,paths,..},_)) if remember_denial == remember && paths.is_empty())
            );
        }
        assert!(plain_approval_reply("id", ApprovalKind::Other, &options, "always deny").is_err());
        assert!(matches!(
            plain_approval_reply("id", ApprovalKind::Other, &options, "n"),
            Ok((
                Request::ApprovalDecision {
                    approved: false,
                    remember_denial: false,
                    ..
                },
                _
            ))
        ));
        assert!(plain_approval_reply("id", ApprovalKind::Promotion, &options, "y folder").is_err());
    }

    #[test]
    fn resolved_promotion_releases_the_next_plain_prompt() {
        let mut prompts = VecDeque::from([
            Prompt::Approval {
                id: "p".into(),
                kind: ApprovalKind::Promotion,
                path_options: vec![],
            },
            Prompt::Approval {
                id: "next".into(),
                kind: ApprovalKind::Other,
                path_options: vec![],
            },
        ]);
        remove_resolved_prompt(
            &mut prompts,
            &Event::PromotionApprovalResolved {
                promotion_id: "unrelated".into(),
            },
        );
        assert_eq!(prompts.len(), 2);
        remove_resolved_prompt(
            &mut prompts,
            &Event::PromotionApprovalResolved {
                promotion_id: "p".into(),
            },
        );
        assert!(
            matches!(prompts.front(), Some(Prompt::Approval { id, kind: ApprovalKind::Other, .. }) if id == "next")
        );
    }

    /// A restarted stream never prints as one run-on answer (#890).
    #[test]
    fn a_restarted_stream_is_marked() {
        let mut streaming = false;
        let delta = |d: &str| Event::MessageDelta {
            session_id: "s".into(),
            run_id: "r".into(),
            delta: d.into(),
        };
        let mut out = String::new();
        for ev in [
            delta("Hello wor"),
            Event::StreamRestarted {
                session_id: "s".into(),
                run_id: "r".into(),
            },
            delta("Hello world"),
        ] {
            if let Some(t) = format_event(&ev, &mut streaming, "") {
                out.push_str(&t);
            }
        }
        assert!(!out.contains("worHello"), "{out}");
        assert!(out.contains("starts again"), "{out}");
        assert!(out.ends_with("Formless: Hello world"), "{out}");
    }

    #[test]
    fn events_print_harness_answers_without_streaming() {
        let message = serde_json::from_value(serde_json::json!({
            "id":"m", "session_id":"s", "seq":2, "role":"assistant",
            "content":"harness reply", "created_at":"", "meta":"{\"harness\":\"Claude\"}"
        }))
        .unwrap();
        let appended = Event::MessageAppended {
            session_id: "s".into(),
            message,
        };
        assert_eq!(
            format_event(&appended, &mut false, "").as_deref(),
            Some("Formless: harness reply")
        );
    }

    #[test]
    fn events_print_as_plain_sentences() {
        let mut streaming = false;
        let delta = |d: &str| Event::MessageDelta {
            session_id: "s".into(),
            run_id: "r".into(),
            delta: d.into(),
        };
        assert_eq!(
            format_event(&delta("Hel"), &mut streaming, "").unwrap(),
            "Formless: Hel"
        );
        assert_eq!(
            format_event(&delta("lo"), &mut streaming, "").unwrap(),
            "lo"
        );
        let started = Event::ToolCallStarted {
            invocation_id: None,
            session_id: "s".into(),
            run_id: "r".into(),
            tool_name: "fetch".into(),
            version: 1,
            arguments: String::new(),
            depth: 0,
        };
        // A tool after streamed text starts on its own line.
        assert_eq!(
            format_event(&started, &mut streaming, "").unwrap(),
            "\nTool started: fetch."
        );
        let approval = Event::ApprovalRequested {
            context: None,
            path_options: Default::default(),
            approval_id: "a".into(),
            session_id: "s".into(),
            tool_name: "fetch".into(),
            version: 1,
            capabilities: vec!["net:example.com".into()],
            memory_mb: 64,
            detail: None,
            already_allowed: vec![],
            code_preview: None,
            tool_id: None,
            batch: None,
        };
        let text = format_event(&approval, &mut streaming, "").unwrap();
        assert!(
            text.contains("net:example.com (can reach example.com over the network)"),
            "{text}"
        );
        assert!(text.ends_with("or n to deny this request."));
        assert!(!text.contains("always deny"));
        let mut sensitive = approval.clone();
        if let Event::ApprovalRequested {
            capabilities,
            detail,
            tool_id,
            ..
        } = &mut sensitive
        {
            *tool_id = Some("reader".into());
            *capabilities = vec!["fs:read-sensitive:/private/project/token\u{200b}.json".into()];
            *detail = Some("Pinned reader v2 requests credential access\u{e0061}".into());
        }
        let text = format_event(&sensitive, &mut streaming, "").unwrap();
        assert!(text.ends_with("n or N to deny once, or type always deny to remember the denial."));
        assert!(text.contains("Pinned reader v2 requests credential access⟨U+E0061⟩"));
        assert!(text.contains("fs:read-sensitive:/private/project/token⟨U+200B⟩.json"));
        assert!(text.contains("exact approved path identity only, not descendants"));
        assert!(text.contains("may flow to the model provider"));
        let no_box_drawing = |s: &str| !s.chars().any(|c| ('\u{2500}'..='\u{257f}').contains(&c));
        assert!(no_box_drawing(&text));
        let q = Question {
            question: "Which db?".into(),
            header: None,
            options: vec![QuestionOption {
                label: "Postgres".into(),
                description: Some("relational".into()),
            }],
            multi_select: false,
        };
        assert_eq!(
            question_text(&q, 1, 2),
            "Question 1 of 2: Which db?\n  1. Postgres, relational\nType an option number or your own answer."
        );
    }

    #[test]
    fn ollama_pull_progress_and_incomplete_completion_print_as_plain_text() {
        let mut streaming = false;
        let progress = Event::ModelPullProgress {
            model: "llama3".into(),
            requested_model: None,
            status: "pulling".into(),
            completed: Some(1),
            total: Some(2),
            done: false,
            error: None,
            pull_id: Some("pull-1".into()),
            provider: Some("local".into()),
            expected_size: Some(20),
            warning: Some("low disk".into()),
        };
        let output = format_event(&progress, &mut streaming, "").unwrap();
        assert!(
            output.contains("Pull [pull-1] llama3: pulling 50%"),
            "{output}"
        );
        assert!(output.contains("expected size 20 bytes"), "{output}");
        assert!(output.contains("warning: low disk"), "{output}");
        let incomplete = Event::ModelPullProgress {
            model: "B".into(),
            requested_model: Some("A".into()),
            status: "incomplete".into(),
            completed: None,
            total: None,
            done: true,
            error: Some("pull ended before completing".into()),
            pull_id: Some("pull-1".into()),
            provider: Some("local".into()),
            expected_size: None,
            warning: None,
        };
        let output = format_event(&incomplete, &mut streaming, "").unwrap();
        assert!(output.contains("is incomplete"), "{output}");
        assert!(output.contains("`/pull A --provider local`"), "{output}");
    }
}

#[cfg(test)]
mod pull_command_tests {
    use super::*;

    #[test]
    fn plain_pull_commands_create_start_and_cancel_requests() {
        assert!(matches!(
            plain_pull_request("llama3 --provider remote", None),
            Ok(Request::OllamaPull { model, provider: Some(provider) })
                if model == "llama3" && provider == "remote"
        ));
        assert!(matches!(
            plain_pull_request("cancel", Some("pull-active")),
            Ok(Request::CancelOllamaPull { pull_id }) if pull_id == "pull-active"
        ));
        assert!(matches!(
            plain_pull_request("cancel pull-explicit", None),
            Ok(Request::CancelOllamaPull { pull_id }) if pull_id == "pull-explicit"
        ));
    }

    #[test]
    fn plain_pull_dispatch_sends_the_parsed_request() {
        let mut sent = None;
        let request_id = dispatch_plain_pull("llama3 --provider remote", None, |request| {
            sent = Some(request);
            42
        })
        .unwrap();
        assert_eq!(request_id, 42);
        assert!(matches!(
            sent,
            Some(Request::OllamaPull { model, provider: Some(provider) })
                if model == "llama3" && provider == "remote"
        ));
    }

    #[test]
    fn interleaved_progress_does_not_retarget_plain_cancel_id() {
        let mut pulls = PullTracker::default();
        let earlier = pulls.begin();
        let latest = pulls.begin();
        pulls.acknowledge(latest, "pull-latest".into());
        pulls.acknowledge(earlier, "pull-earlier".into());
        assert!(matches!(
            plain_pull_request("cancel", pulls.current_id()),
            Ok(Request::CancelOllamaPull { pull_id }) if pull_id == "pull-latest"
        ));
        pulls.complete("pull-latest");
        assert!(matches!(
            plain_pull_request("cancel", pulls.current_id()),
            Ok(Request::CancelOllamaPull { pull_id }) if pull_id == "pull-earlier"
        ));
    }

    #[test]
    fn plain_pull_feature_gate_rejects_daemons_without_tracked_pull_support() {
        assert!(plain_pull_jobs_supported(&serde_json::json!({
            "features": [formless_protocol::OLLAMA_PULL_JOBS_FEATURE]
        })));
        assert!(!plain_pull_jobs_supported(
            &serde_json::json!({"features": []})
        ));
        assert!(!plain_pull_jobs_supported(&serde_json::Value::Null));
    }
}

#[cfg(test)]
#[path = "plain_reply_ack_tests.rs"]
mod reply_ack_tests;

#[cfg(test)]
#[path = "plain_pause_restore_tests.rs"]
mod pause_restore_tests;

#[cfg(test)]
mod docs_topic_tests {
    #[test]
    fn plain_docs_reads_bundled_text_with_either_flag_position() {
        for input in ["--text docker", "docker --text"] {
            let lines = super::docs_lines(input);
            assert!(lines[0].starts_with("Bundled guide"));
            assert!(lines
                .join("\n")
                .contains(include_str!("../../../docs/docker.md").trim_end()));
            assert!(lines
                .iter()
                .any(|line| line.contains("Current online copy")));
        }
        assert!(super::docs_lines("--text nope")[0].contains("unknown docs topic"));
        assert!(super::docs_lines("s --text")[0].contains("ambiguous docs topic"));
    }

    #[test]
    fn plain_docs_reports_unknown_ambiguous_and_the_gallery_without_launching() {
        let unknown = super::docs_lines("nope");
        assert!(unknown[0].contains("unknown docs topic \"nope\""));
        let ambiguous = super::docs_lines("s");
        assert!(ambiguous[0].contains("ambiguous docs topic \"s\": matches skills, spec"));
        for lines in [unknown, ambiguous] {
            assert!(lines[1].contains("Topics:") && lines[1].contains("troubleshooting"));
        }
        assert!(super::docs_lines("")[0].ends_with("docs/gallery.md"));
        assert!(super::docs_lines("spe")[0].ends_with("SPEC.md"));
    }
}

#[cfg(test)]
mod session_list_paging_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn session(n: usize) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "id": format!("session-{n:03}"),
            "name": format!("Session {n:03}"),
            "created_at": "2026-01-01",
            "updated_at": "2026-01-01"
        }))
        .unwrap()
    }

    #[test]
    fn plain_list_fetches_only_the_requested_bounded_prefix() {
        let (client, sent) = DaemonClient::recording();
        let sent = RefCell::new(sent);
        let answers = RefCell::new(VecDeque::from([
            Ok(serde_json::to_value(SessionListPage {
                sessions: (0..200).map(session).collect(),
                total: 250,
                next_cursor: Some("cursor-1".into()),
                resume_id: None,
            })
            .unwrap()),
            Ok(serde_json::to_value(SessionListPage {
                sessions: (200..250).map(session).collect(),
                total: 250,
                next_cursor: None,
                resume_id: None,
            })
            .unwrap()),
        ]));
        let call = Cell::new(0);
        let wait = |id| {
            let request: RequestEnvelope =
                serde_json::from_str(&sent.borrow().try_recv().unwrap()).unwrap();
            assert_eq!(request.id, id);
            match call.get() {
                0 => assert!(matches!(
                    request.request,
                    Request::ListSessionsPage {
                        limit: Some(200),
                        cursor: None,
                        ..
                    }
                )),
                1 => assert!(matches!(
                    request.request,
                    Request::ListSessionsPage {
                        limit: Some(200),
                        cursor: Some(ref cursor),
                        ..
                    } if cursor == "cursor-1"
                )),
                _ => panic!("unexpected page request"),
            }
            call.set(call.get() + 1);
            answers.borrow_mut().pop_front().unwrap()
        };
        let sessions = list_sessions_bounded(&client, &wait, 250).unwrap();
        assert_eq!(sessions.len(), 250);
        assert_eq!(sessions.last().unwrap().id, "session-249");
    }

    #[test]
    fn plain_list_falls_back_only_for_unsupported_page_requests() {
        let (client, sent) = DaemonClient::recording();
        let sent = RefCell::new(sent);
        let answers = RefCell::new(VecDeque::from([
            Err(anyhow::anyhow!("unsupported: request")),
            Ok(serde_json::json!([session(1), session(2)])),
        ]));
        let page_request = Cell::new(true);
        let wait = |id| {
            let request: RequestEnvelope =
                serde_json::from_str(&sent.borrow().try_recv().unwrap()).unwrap();
            assert_eq!(request.id, id);
            if page_request.replace(false) {
                assert!(matches!(request.request, Request::ListSessionsPage { .. }));
            } else {
                assert!(matches!(request.request, Request::ListSessions));
            }
            answers.borrow_mut().pop_front().unwrap()
        };
        let sessions = list_sessions_bounded(&client, &wait, 1).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "session-001");
    }
}
