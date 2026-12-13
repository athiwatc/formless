//! Read-only evidence from the current connection's latest Session read.
//! Never retain arguments, reconstruct a live prompt, or answer from inventory.
use super::{bold_fg, App, Color, Event, Line};
use serde_json::Value;

#[derive(Default)]
pub(super) struct State {
    pub(super) read: Option<u64>,
    shown: Option<Identity>,
}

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
            && self.running()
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

    pub(super) fn step_notice_line(&self) -> Option<Line<'static>> {
        let (session, run) = self.notice_context()?;
        let shown = self.step_notice.shown.as_ref()?;
        (shown.session == session && shown.run == run).then(|| Line::styled(
            "  Pending Step review detected. Use a client showing the live prompt, or /stop this Run.",
            bold_fg(self.color, Color::Magenta),
        ))
    }
}
