//! Read-only evidence from the current connection's latest Session read.
//! Attachment never captures the composer or retains arguments. Explicit
//! review re-reads the same pending identity before presenting controls.
use super::{bold_fg, App, Color, Event, Line, Pending, PendingStep, Request, View};
use serde_json::Value;

#[derive(Default)]
pub(super) struct State {
    pub(super) read: Option<u64>,
    shown: Option<Identity>,
}

#[derive(PartialEq, Eq)]
struct Identity {
    session: String,
    run: String,
    step: String,
}

impl State {
    /// The caller filters by Session. A newer transition always supersedes
    /// an outstanding read; an older, unrelated resolution can't dismiss a
    /// different Step already on screen.
    pub(super) fn observe(&mut self, event: &Event) {
        let retire = match event {
            Event::RunStarted { .. } | Event::StepPending { .. } => true,
            Event::StepResolved { step_id, .. } => {
                self.shown.as_ref().is_some_and(|s| s.step == *step_id)
            }
            Event::RunFinished { run_id, .. } | Event::RunPaused { run_id, .. } => {
                self.shown.as_ref().is_some_and(|s| s.run == *run_id)
            }
            _ => return,
        };
        self.read = None;
        if retire {
            self.shown = None;
        }
    }
}

impl App {
    fn notice_context(&self) -> Option<(&str, &str)> {
        let (run, false) = self.live_run.as_ref()? else {
            return None;
        };
        let session = self.current.as_deref()?;
        (self.client.is_some()
            && self.offline.is_none()
            && self.step.is_none()
            && self.step_mode
            && !run.is_empty()
            && !session.is_empty())
        .then_some((session, run.as_str()))
    }

    fn notice_identity(&self, value: &Value) -> Option<Identity> {
        let (session, run) = self.notice_context()?;
        let latest = &value["latest_run"];
        let inventory = &value["pending_steps"];
        let [prompt] = inventory["prompts"].as_array()?.as_slice() else {
            return None;
        };
        let step = prompt["step_id"].as_str()?;
        let tool = prompt["tool_name"].as_str()?;
        let preview = prompt["arguments_preview"].as_str()?;
        if value["session"]["id"] != session
            || value["running"] != true
            || value["step_mode"] != true
            || latest["session_id"] != session
            || latest["run_id"] != run
            || latest["status"] != "running"
            || inventory["more"] != false
            || prompt["session_id"] != session
            || prompt["run_id"] != run
            || [step, tool, session, run]
                .iter()
                .any(|id| id.is_empty() || id.len() > 512 || id.chars().any(char::is_control))
            || prompt["index"].as_u64()? >= prompt["count"].as_u64()?
            || preview.len() > formless_protocol::STEP_PREVIEW_BYTES
            || prompt["arguments_bytes"].as_u64()? != preview.len() as u64
        {
            return None;
        }
        Some(Identity {
            session: session.into(),
            run: run.into(),
            step: step.into(),
        })
    }

    pub(super) fn restore_step_notice(&mut self, request: u64, value: &Value) {
        if self.step_notice.read == Some(request) {
            self.step_notice.read = None;
            self.step_notice.shown = self.notice_identity(value);
        }
    }

    fn current_step_notice(&self) -> Option<&Identity> {
        let (session, run) = self.notice_context()?;
        self.step_notice
            .shown
            .as_ref()
            .filter(|shown| shown.session == session && shown.run == run)
    }

    pub(super) fn step_notice_line(&self) -> Option<Line<'static>> {
        self.current_step_notice()?;
        Some(Line::styled(
            "  Pending Step review detected. /review-step checks the live prompt; /stop interrupts the Run.",
            bold_fg(self.color, Color::Magenta),
        ))
    }

    pub(super) fn request_step_review(&mut self) {
        let Some(shown) = self.current_step_notice() else {
            self.notes.push("No pending Step notice to review.".into());
            return;
        };
        self.request(
            Pending::ReviewStep,
            Request::GetSessionPage {
                id: shown.session.clone(),
                after_seq: None,
                known_revision: None,
                before_seq: None,
                limit: Some(1),
            },
        );
    }

    pub(super) fn finish_step_review(&mut self, request: u64, value: &Value) {
        // Newer reads, live events and reconnects all invalidate this request.
        if self.step_notice.read != Some(request) {
            return;
        }
        self.step_notice.read = None;
        if self.view != View::Chat || !self.input.is_empty() {
            self.notes
                .push("Review cancelled. Use /review-step again with the composer empty.".into());
            return;
        }
        let prompt = self
            .notice_identity(value)
            .filter(|fresh| self.current_step_notice() == Some(fresh))
            .and_then(|_| {
                serde_json::from_value::<formless_protocol::PendingStep>(
                    value["pending_steps"]["prompts"][0].clone(),
                )
                .ok()
            });
        self.step_notice = Default::default();
        let Some(prompt) = prompt else {
            self.notes
                .push("Step changed or unavailable. No decision sent.".into());
            return;
        };
        // No RunStarted event is required on attach. Esc in the editor must
        // still interrupt this confirmed running Session, not just clear text.
        self.set_session_running(&prompt.session_id, true);
        self.set_activity(format!("step mode: waiting before {}", prompt.tool_name));
        self.step = Some(PendingStep {
            step_id: prompt.step_id,
            tool_name: prompt.tool_name,
            arguments: prompt.arguments_preview,
            draft: None,
            index: prompt.index,
            count: prompt.count,
        });
    }
}
