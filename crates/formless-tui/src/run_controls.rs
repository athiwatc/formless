//! Readback of per-Run controls. Never carry a verdict onto a newer Run,
//! or release a pending /limit because an older terminal event arrived.
use formless_protocol::RunStepLimit;
use ratatui::text::Line;
use serde_json::Value;

#[derive(Default)]
pub(super) struct RunControls {
    rating: Option<(String, String)>,
    pub(super) step_limit: Option<RunStepLimit>,
}

impl RunControls {
    pub(super) fn snapshot(result: &Value) -> Self {
        let mut state = Self {
            rating: None,
            step_limit: serde_json::from_value(result["step_limit"].clone()).ok(),
        };
        state.rated(&result["last_finished_run"]);
        state
    }

    pub(super) fn rated(&mut self, result: &Value) {
        let Some(run) = result["run_id"].as_str() else {
            return;
        };
        match result["rating"].as_str() {
            Some(rating @ ("good" | "bad")) => self.rating = Some((run.into(), rating.into())),
            Some("") if self.rating.as_ref().is_some_and(|(id, _)| id == run) => self.rating = None,
            _ => {}
        }
    }

    fn restore_profile(&mut self) {
        self.step_limit = self
            .step_limit
            .as_ref()
            .and_then(|cap| cap.profile_steps)
            .map(|steps| RunStepLimit {
                run_id: None,
                max_steps: Some(steps),
                profile_steps: Some(steps),
                waived: false,
            });
    }

    pub(super) fn started(&mut self, run: &str) {
        if self
            .step_limit
            .as_ref()
            .and_then(|cap| cap.run_id.as_deref())
            .is_some_and(|id| id != run)
        {
            self.restore_profile();
        }
        if let Some(cap) = &mut self.step_limit {
            cap.run_id = Some(run.into());
        }
    }

    pub(super) fn ended(&mut self, run: &str, status: &str) {
        if self
            .step_limit
            .as_ref()
            .and_then(|cap| cap.run_id.as_deref())
            == Some(run)
        {
            self.restore_profile();
        }
        if status != "paused" && self.rating.as_ref().is_some_and(|(id, _)| id != run) {
            self.rating = None;
        }
    }

    pub(super) fn line(&self) -> Option<Line<'static>> {
        let mut labels = vec![];
        if let Some((_, rating)) = &self.rating {
            labels.push(format!("Last finished Run: rated {rating} · /unrate"));
        }
        if let Some(cap) = &self.step_limit {
            if cap.waived {
                labels.push("This Run: step limit waived".into());
            } else if let Some(n) = cap.max_steps {
                let which = if cap.run_id.is_some() {
                    "This Run"
                } else {
                    "Next Run"
                };
                labels.push(format!("{which}: {n} steps"));
            }
        }
        (!labels.is_empty()).then(|| Line::raw(labels.join(" · ")))
    }
}
